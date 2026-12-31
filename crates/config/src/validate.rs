use crate::error::{ConfigError, ErrorCode};
use crate::model::{BUILTIN_BUFFERS, NodeConfig, Transport, buffer_spec};
use crate::parser;
use crate::resolve;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct ValidateOptions {
    /// When false, skip token/cert/master-key filesystem checks (offline fixture syntax).
    pub check_secrets_readable: bool,
    /// Require every entrypoint to declare tls or plaintext (016 / first-binary).
    pub require_transport: bool,
    /// Require internode + replication entrypoints (016 first-binary).
    pub require_cluster_ports: bool,
    /// Require cluster.master_key_file when cluster block present.
    pub require_master_key: bool,
    /// When true, reject otel/kafka/syslog/slow_query-on/audit-on (first-binary).
    pub reject_slice9_observability: bool,
    /// When true, reject `jobs.enabled on` (first-binary; 010).
    pub reject_slice10_jobs: bool,
    /// When true, reject UI/Kafka/syslog ingest (first-binary; 009).
    pub reject_slice11_ui_ingest: bool,
}

impl Default for ValidateOptions {
    fn default() -> Self {
        Self {
            check_secrets_readable: true,
            require_transport: false,
            require_cluster_ports: false,
            require_master_key: false,
            reject_slice9_observability: false,
            reject_slice10_jobs: false,
            reject_slice11_ui_ingest: false,
        }
    }
}

impl ValidateOptions {
    pub fn first_binary() -> Self {
        Self {
            check_secrets_readable: true,
            require_transport: true,
            require_cluster_ports: true,
            require_master_key: true,
            reject_slice9_observability: true,
            reject_slice10_jobs: true,
            reject_slice11_ui_ingest: true,
        }
    }

    pub fn fixtures_offline() -> Self {
        Self {
            check_secrets_readable: false,
            require_transport: false,
            require_cluster_ports: false,
            require_master_key: false,
            reject_slice9_observability: false,
            reject_slice10_jobs: false,
            reject_slice11_ui_ingest: false,
        }
    }

    /// Slice 9 / complete-product: allow tenant OTel/Kafka/syslog/slow_query/audit.
    pub fn observability_catalog() -> Self {
        Self {
            check_secrets_readable: true,
            require_transport: true,
            require_cluster_ports: true,
            require_master_key: true,
            reject_slice9_observability: false,
            reject_slice10_jobs: true,
            reject_slice11_ui_ingest: true,
        }
    }

    /// Slice 10: migration / backup jobs allowed.
    pub fn migration_backup() -> Self {
        Self {
            check_secrets_readable: true,
            require_transport: true,
            require_cluster_ports: true,
            require_master_key: true,
            reject_slice9_observability: false,
            reject_slice10_jobs: false,
            reject_slice11_ui_ingest: true,
        }
    }

    /// Slice 11 / complete-product: UI + Kafka/syslog ingest allowed.
    pub fn complete_product() -> Self {
        Self {
            check_secrets_readable: true,
            require_transport: true,
            require_cluster_ports: true,
            require_master_key: true,
            reject_slice9_observability: false,
            reject_slice10_jobs: false,
            reject_slice11_ui_ingest: false,
        }
    }
}

pub fn parse_validate(
    text: &str,
    path: &Path,
    overrides: &[String],
    handler_names: &[&str],
    opts: ValidateOptions,
) -> Result<(NodeConfig, Vec<ConfigError>), Vec<ConfigError>> {
    let file = path.display().to_string();
    let doc = parser::parse(text, &file)?;
    let cfg = resolve::resolve(&doc, &file, overrides)?;
    let mut errors = validate(&cfg, &file, handler_names, &opts);
    if errors.is_empty() {
        Ok((cfg, Vec::new()))
    } else {
        // still return cfg? No — collect-all errors
        errors.sort_by(|a, b| (a.line, a.col).cmp(&(b.line, b.col)));
        Err(errors)
    }
}

pub fn validate(
    cfg: &NodeConfig,
    file: &str,
    handler_names: &[&str],
    opts: &ValidateOptions,
) -> Vec<ConfigError> {
    let mut errors = Vec::new();
    let known: BTreeSet<&str> = handler_names.iter().copied().collect();

    if cfg.node_name.is_empty() || cfg.node_name.len() > 253 {
        errors.push(ConfigError::new(
            file,
            0,
            0,
            "node.name",
            ErrorCode::BadLiteral,
            "node.name must be non-empty and <= 253 chars",
        ));
    }

    if let Some(t) = cfg.threads {
        if t < 1 {
            errors.push(ConfigError::new(
                file,
                0,
                0,
                "runtime.threads",
                ErrorCode::ThreadsOutOfRange,
                format!("runtime.threads must be >= 1, got {t}"),
            ));
        }
    }

    let drain = cfg.drain_timeout;
    if drain < Duration::from_secs(1) || drain > Duration::from_secs(24 * 3600) {
        errors.push(ConfigError::new(
            file,
            0,
            0,
            "runtime.drain_timeout",
            ErrorCode::DrainTimeoutOutOfRange,
            format!("runtime.drain_timeout out of range {:?}", drain),
        ));
    }

    let levels = ["error", "warn", "info", "debug", "trace"];
    if !levels.contains(&cfg.log_level.as_str()) {
        errors.push(ConfigError::new(
            file,
            0,
            0,
            "log.level",
            ErrorCode::BadLiteral,
            format!("invalid log.level '{}'", cfg.log_level),
        ));
    }
    if cfg.log_format != "text" && cfg.log_format != "json" {
        errors.push(ConfigError::new(
            file,
            0,
            0,
            "log.format",
            ErrorCode::BadLiteral,
            format!("invalid log.format '{}'", cfg.log_format),
        ));
    }

    let mut admin_enabled = false;
    let mut admin_http_enabled = false;
    let mut seen_addr: BTreeMap<(String, u16), String> = BTreeMap::new();
    let mut seen_names: BTreeSet<String> = BTreeSet::new();
    let mut has_internode = false;
    let mut has_replication = false;

    for ep in &cfg.entrypoints {
        if ep.port == 0 {
            errors.push(ConfigError::new(
                file,
                0,
                0,
                "entrypoint.port",
                ErrorCode::EntrypointMissingPort,
                format!("entrypoint '{}' has no 'port'", ep.name),
            ));
        }
        if ep.handler.is_empty() {
            errors.push(ConfigError::new(
                file,
                0,
                0,
                "entrypoint.handler",
                ErrorCode::EntrypointMissingHandler,
                format!("entrypoint '{}' has no 'handler'", ep.name),
            ));
        } else if !known.contains(ep.handler.as_str()) {
            let mut list: Vec<&str> = handler_names.to_vec();
            list.sort();
            errors.push(ConfigError::new(
                file,
                0,
                0,
                "entrypoint.handler",
                ErrorCode::EntrypointUnknownHandler,
                format!(
                    "entrypoint '{}': unknown handler '{}'; known handlers: {:?}",
                    ep.name, ep.handler, list
                ),
            ));
        }

        if ep.handler == "admin" {
            admin_enabled = true;
        }
        if ep.handler == "admin-http" {
            admin_http_enabled = true;
        }
        if ep.handler == "internode" {
            has_internode = true;
        }
        if ep.handler == "replication" {
            has_replication = true;
        }

        if opts.require_transport && ep.transport == Transport::Undeclared {
            errors.push(ConfigError::new(
                file,
                0,
                0,
                "entrypoint.transport",
                ErrorCode::TransportUndeclared,
                format!(
                    "entrypoint '{}' must declare tls {{…}} or plaintext;",
                    ep.name
                ),
            ));
        }

        let key = (ep.address.clone(), ep.port);
        if let Some(prev) = seen_addr.insert(key.clone(), ep.name.clone()) {
            errors.push(ConfigError::new(
                file,
                0,
                0,
                "entrypoint.address",
                ErrorCode::EntrypointDuplicateAddress,
                format!(
                    "entrypoint '{}' and '{}' both listen on {}:{}",
                    prev, ep.name, ep.address, ep.port
                ),
            ));
        }
        if !seen_names.insert(ep.name.clone()) {
            errors.push(ConfigError::new(
                file,
                0,
                0,
                "entrypoint.name",
                ErrorCode::EntrypointDuplicateName,
                format!("entrypoint name '{}' used twice", ep.name),
            ));
        }

        if let Some(tls) = &ep.tls {
            if tls.certificate.contains("-----BEGIN") || tls.key.contains("-----BEGIN") {
                errors.push(ConfigError::new(
                    file,
                    0,
                    0,
                    "entrypoint.tls",
                    ErrorCode::CertInlineForbidden,
                    "certificate material must be referenced by path, not inlined",
                ));
            }
            if tls.certificate.starts_with("vault:") {
                errors.push(ConfigError::new(
                    file,
                    0,
                    0,
                    "entrypoint.tls.certificate",
                    ErrorCode::CertRefSchemeUnsupported,
                    "certificate reference scheme 'vault' is not supported in this version",
                ));
            }
        }
    }

    // Admin enable/disable rules
    if !admin_enabled && !cfg.disable_admin {
        errors.push(ConfigError::new(
            file,
            0,
            0,
            "admin",
            ErrorCode::AdminHandlerUndeclared,
            "handler 'admin' must be explicitly enabled (an entrypoint with 'handler admin;') or disabled ('disable admin;')",
        ));
    }
    if admin_enabled && cfg.disable_admin {
        errors.push(ConfigError::new(
            file,
            0,
            0,
            "admin",
            ErrorCode::AdminHandlerConflict,
            "handler 'admin' is both disabled and declared on an entrypoint",
        ));
    }
    if !admin_http_enabled && !cfg.disable_admin_http {
        errors.push(ConfigError::new(
            file,
            0,
            0,
            "admin-http",
            ErrorCode::AdminHandlerUndeclared,
            "handler 'admin-http' must be explicitly enabled or disabled ('disable admin-http;')",
        ));
    }
    if admin_http_enabled && cfg.disable_admin_http {
        errors.push(ConfigError::new(
            file,
            0,
            0,
            "admin-http",
            ErrorCode::AdminHandlerConflict,
            "handler 'admin-http' is both disabled and declared on an entrypoint",
        ));
    }

    if (admin_enabled || admin_http_enabled) && cfg.admin_token_file.is_none() {
        errors.push(ConfigError::new(
            file,
            0,
            0,
            "admin.token_file",
            ErrorCode::AdminTokenRequired,
            "admin { token_file } is required when an admin handler is enabled",
        ));
    }
    if opts.check_secrets_readable {
        if let Some(p) = &cfg.admin_token_file {
            match std::fs::read_to_string(p) {
                Ok(s) if s.trim().is_empty() => errors.push(ConfigError::new(
                    file,
                    0,
                    0,
                    "admin.token_file",
                    ErrorCode::AdminTokenUnreadable,
                    format!("cannot read admin token file '{p}': empty"),
                )),
                Ok(_) => {}
                Err(e) => errors.push(ConfigError::new(
                    file,
                    0,
                    0,
                    "admin.token_file",
                    ErrorCode::AdminTokenUnreadable,
                    format!("cannot read admin token file '{p}': {e}"),
                )),
            }
        }
    }

    for (name, cap) in &cfg.buffers {
        match buffer_spec(name) {
            None => {
                let known: Vec<&str> = BUILTIN_BUFFERS.iter().map(|(n, ..)| *n).collect();
                errors.push(ConfigError::new(
                    file,
                    0,
                    0,
                    "buffers",
                    ErrorCode::BufferUnknown,
                    format!("unknown buffer '{name}'; known buffers: {known:?}"),
                ));
            }
            Some((_, min, max)) if *cap < min || *cap > max => {
                errors.push(ConfigError::new(
                    file,
                    0,
                    0,
                    "buffers",
                    ErrorCode::BufferOutOfRange,
                    format!("buffer '{name}' capacity {cap} outside accepted range {min}..={max}"),
                ));
            }
            Some(_) => {}
        }
    }

    if opts.require_cluster_ports {
        if !has_internode {
            errors.push(ConfigError::new(
                file,
                0,
                0,
                "entrypoint.internode",
                ErrorCode::InternodeRequired,
                "internode entrypoint is required for this profile",
            ));
        }
        if !has_replication {
            errors.push(ConfigError::new(
                file,
                0,
                0,
                "entrypoint.replication",
                ErrorCode::ReplicationRequired,
                "replication entrypoint is required for this profile",
            ));
        }
    }

    if opts.require_master_key {
        match cfg.effective_master_key_file() {
            None if cfg.cluster.name.is_some() || cfg.cluster.bootstrap => {
                errors.push(ConfigError::new(
                    file,
                    0,
                    0,
                    "keys.master_key_file",
                    ErrorCode::MasterKeyRequired,
                    "keys { master_key_file } (or cluster alias) is required",
                ));
            }
            Some(p) if opts.check_secrets_readable => {
                let path = Path::new(p);
                // FR-008 / T051: optional laptop bootstrap generates a 32-byte 0600 master.
                if !path.exists() {
                    if cfg.keys.create_master_if_absent {
                        if let Err(e) =
                            spacestorage_crypto::MasterKey::generate_and_write_blocking(path)
                        {
                            errors.push(ConfigError::new(
                                file,
                                0,
                                0,
                                "keys.master_key_file",
                                ErrorCode::MasterKeyUnreadable,
                                format!("cannot create master key '{p}': {e}"),
                            ));
                        }
                    } else {
                        errors.push(ConfigError::new(
                            file,
                            0,
                            0,
                            "keys.master_key_file",
                            ErrorCode::MasterKeyRequired,
                            format!(
                                "master key '{p}' is missing (set create_master_if_absent to generate)"
                            ),
                        ));
                    }
                }
                if path.exists() {
                    match std::fs::metadata(path) {
                        Err(e) => {
                            errors.push(ConfigError::new(
                                file,
                                0,
                                0,
                                "keys.master_key_file",
                                ErrorCode::MasterKeyUnreadable,
                                format!("cannot read master key '{p}': {e}"),
                            ));
                        }
                        Ok(meta) => {
                            #[cfg(unix)]
                            {
                                use std::os::unix::fs::PermissionsExt;
                                let mode = meta.permissions().mode() & 0o777;
                                if mode != 0o600 {
                                    errors.push(ConfigError::new(
                                        file,
                                        0,
                                        0,
                                        "keys.master_key_file",
                                        ErrorCode::MasterKeyPermissions,
                                        format!("master key '{p}' must be mode 0600"),
                                    ));
                                }
                            }
                            match std::fs::read(path) {
                                Err(e) => {
                                    errors.push(ConfigError::new(
                                        file,
                                        0,
                                        0,
                                        "keys.master_key_file",
                                        ErrorCode::MasterKeyUnreadable,
                                        format!("cannot read master key '{p}': {e}"),
                                    ));
                                }
                                Ok(bytes) if bytes.len() != 32 => {
                                    errors.push(ConfigError::new(
                                        file,
                                        0,
                                        0,
                                        "keys.master_key_file",
                                        ErrorCode::MasterKeyUnreadable,
                                        format!("master key '{p}' must be exactly 32 bytes"),
                                    ));
                                }
                                Ok(_) => {}
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        if cfg.cluster.topology_ladder.is_empty() && cfg.cluster.name.is_some() {
            errors.push(ConfigError::new(
                file,
                0,
                0,
                "cluster.topology_ladder",
                ErrorCode::TopologyLadderRequired,
                "topology_ladder is required after resolve",
            ));
        }
    }

    // storage.sync none refused outside SPACESTORAGE_TEST=1
    if let Some(sync) = cfg.storage.sync.as_deref() {
        if sync.eq_ignore_ascii_case("none") {
            let test = std::env::var("SPACESTORAGE_TEST").ok().as_deref() == Some("1");
            if !test {
                errors.push(ConfigError::new(
                    file,
                    0,
                    0,
                    "storage.sync",
                    ErrorCode::SyncNoneNotDurable,
                    "storage { sync none; } is not durable outside SPACESTORAGE_TEST=1",
                ));
            }
        }
    }
    if let Some(0) = cfg.storage.gc_grace_ms {
        errors.push(ConfigError::new(
            file,
            0,
            0,
            "storage.gc_grace",
            ErrorCode::GcGraceTooSmall,
            "gc_grace must be > 0",
        ));
    }

    // 015: limits zeros and product_version 0 (also caught at resolve)
    if let Err(e) = cfg.limits.limits.validate_nonzero() {
        let knob = match &e {
            spacestorage_compat::CompatError::LimitsZero { knob } => knob.clone(),
            _ => "limits".into(),
        };
        errors.push(ConfigError::new(
            file,
            0,
            0,
            format!("limits.{knob}"),
            ErrorCode::LimitsZero,
            format!("limits_zero{{knob:{knob}}}"),
        ));
    }
    if let Some(0) = cfg.cluster.product_version {
        errors.push(ConfigError::new(
            file,
            0,
            0,
            "cluster.product_version",
            ErrorCode::ProductVersionZero,
            "product_version_zero",
        ));
    }

    // 005: query admission validation
    if cfg.query.max_concurrent_per_node == Some(0)
        || cfg.query.max_concurrent_per_namespace == Some(0)
    {
        errors.push(ConfigError::new(
            file,
            0,
            0,
            "query.max_concurrent",
            ErrorCode::QueryMaxConcurrentZero,
            "query_max_concurrent_zero",
        ));
    }
    if cfg.query.max_memory == Some(0) {
        errors.push(ConfigError::new(
            file,
            0,
            0,
            "query.max_memory",
            ErrorCode::QueryMaxMemoryZero,
            "query_max_memory_zero",
        ));
    }
    if cfg.query.default_concurrency == Some(0) {
        errors.push(ConfigError::new(
            file,
            0,
            0,
            "query.default_concurrency",
            ErrorCode::QueryConcurrencyZero,
            "query_concurrency_zero",
        ));
    }

    // 017: protocols.redis.max_block must be non-negative.
    if cfg.protocols.redis.max_block_negative {
        errors.push(ConfigError::new(
            file,
            0,
            0,
            "protocols.redis.max_block",
            ErrorCode::RedisMaxBlockNegative,
            "protocols.redis.max_block must be >= 0 (unset = stock timeout 0)",
        ));
    }

    // `031` FR-021/FR-022/FR-023: frame/body/request caps, idle timeouts and
    // Pub/Sub queue depth are bounded so an operator cannot configure a value
    // that disables the limit or makes it meaningless.
    const MIN_FRAME_BYTES: u64 = 1024;
    const MAX_FRAME_BYTES: u64 = 4 * 1024 * 1024 * 1024;
    const MIN_IDLE: Duration = Duration::from_secs(1);
    const MAX_IDLE: Duration = Duration::from_secs(24 * 3600);
    const MAX_PUBSUB_QUEUE_DEPTH: u32 = 1_000_000;
    let frame_limits = [
        ("protocols.redis.max_frame_bytes", cfg.protocols.redis.max_frame_bytes),
        (
            "protocols.postgresql.max_message_bytes",
            cfg.protocols.postgresql.max_message_bytes,
        ),
        (
            "protocols.clickhouse.max_body_bytes",
            cfg.protocols.clickhouse.max_body_bytes,
        ),
        (
            "protocols.s3.max_request_bytes",
            cfg.protocols.s3.max_request_bytes,
        ),
        (
            "protocols.webdav.max_request_bytes",
            cfg.protocols.webdav.max_request_bytes,
        ),
        (
            "protocols.cassandra.max_frame_bytes",
            cfg.protocols.cassandra.max_frame_bytes,
        ),
        (
            "protocols.opensearch.max_body_bytes",
            cfg.protocols.opensearch.max_body_bytes,
        ),
        (
            "protocols.prometheus.max_request_bytes",
            cfg.protocols.prometheus.max_request_bytes,
        ),
    ];
    for (setting, value) in frame_limits {
        if value < MIN_FRAME_BYTES || value > MAX_FRAME_BYTES {
            errors.push(ConfigError::new(
                file,
                0,
                0,
                setting,
                ErrorCode::BadLiteral,
                format!(
                    "{setting} = {value} outside accepted range {MIN_FRAME_BYTES}..={MAX_FRAME_BYTES} bytes"
                ),
            ));
        }
    }
    let idle_limits = [
        ("protocols.redis.idle_timeout", cfg.protocols.redis.idle_timeout),
        (
            "protocols.postgresql.idle_timeout",
            cfg.protocols.postgresql.idle_timeout,
        ),
        (
            "protocols.clickhouse.idle_timeout",
            cfg.protocols.clickhouse.idle_timeout,
        ),
        ("protocols.s3.idle_timeout", cfg.protocols.s3.idle_timeout),
        (
            "protocols.webdav.idle_timeout",
            cfg.protocols.webdav.idle_timeout,
        ),
        (
            "protocols.cassandra.idle_timeout",
            cfg.protocols.cassandra.idle_timeout,
        ),
        (
            "protocols.mongodb.idle_timeout",
            cfg.protocols.mongodb.idle_timeout,
        ),
        (
            "protocols.opensearch.idle_timeout",
            cfg.protocols.opensearch.idle_timeout,
        ),
        (
            "protocols.prometheus.idle_timeout",
            cfg.protocols.prometheus.idle_timeout,
        ),
    ];
    for (setting, value) in idle_limits {
        if value < MIN_IDLE || value > MAX_IDLE {
            errors.push(ConfigError::new(
                file,
                0,
                0,
                setting,
                ErrorCode::BadLiteral,
                format!("{setting} = {value:?} outside accepted range 1s..=24h"),
            ));
        }
    }
    let depth = cfg.protocols.redis.pubsub_queue_depth;
    if depth == 0 || depth > MAX_PUBSUB_QUEUE_DEPTH {
        errors.push(ConfigError::new(
            file,
            0,
            0,
            "protocols.redis.pubsub_queue_depth",
            ErrorCode::BadLiteral,
            format!(
                "protocols.redis.pubsub_queue_depth = {depth} outside accepted range 1..={MAX_PUBSUB_QUEUE_DEPTH}"
            ),
        ));
    }

    // 022: protocols.webdav invariants (contracts/config-directives.md).
    {
        let wd = &cfg.protocols.webdav;
        if wd.realm.is_empty() {
            errors.push(ConfigError::new(
                file,
                0,
                0,
                "protocols.webdav.realm",
                ErrorCode::BadLiteral,
                "protocols.webdav.realm must be a non-empty realm string",
            ));
        }
        if wd.lock_timeout_default > wd.lock_timeout_max {
            errors.push(ConfigError::new(
                file,
                0,
                0,
                "protocols.webdav.lock_timeout_max",
                ErrorCode::BadLiteral,
                "protocols.webdav.lock_timeout_max must be >= lock_timeout_default",
            ));
        }
        if wd.propfind_cap == 0 {
            errors.push(ConfigError::new(
                file,
                0,
                0,
                "protocols.webdav.propfind_cap",
                ErrorCode::BadLiteral,
                "protocols.webdav.propfind_cap must be > 0",
            ));
        }
        if !wd.locks_container.starts_with('.') {
            errors.push(ConfigError::new(
                file,
                0,
                0,
                "protocols.webdav.locks_container",
                ErrorCode::BadLiteral,
                "protocols.webdav.locks_container must be a hidden '.'-prefixed container",
            ));
        }
    }

    // 021 FR-117: protocols.prometheus.routing invariants.
    {
        let routing = &cfg.protocols.prometheus.routing;
        if routing.default_repeated {
            errors.push(ConfigError::new(
                file,
                0,
                0,
                "protocols.prometheus.routing.default_container",
                ErrorCode::PrometheusRoutingMultipleDefaults,
                "protocols.prometheus.routing.default_container may be declared at most once",
            ));
        }
        let mut canonical: Vec<(String, &str, &str)> = Vec::new();
        for rule in &routing.rules {
            let setting = format!("protocols.prometheus.routing.rule \"{}\"", rule.name);
            if rule.container.trim().is_empty() || rule.selector.trim().is_empty() {
                errors.push(ConfigError::new(
                    file,
                    0,
                    0,
                    setting,
                    ErrorCode::PrometheusRoutingIncomplete,
                    format!(
                        "routing rule \"{}\" must declare both `container` and `selector`",
                        rule.name
                    ),
                ));
                continue;
            }
            let Some(selector) = crate::model::canonical_prometheus_selector(&rule.selector) else {
                errors.push(ConfigError::new(
                    file,
                    0,
                    0,
                    setting,
                    ErrorCode::PrometheusRoutingInvalidSelector,
                    format!(
                        "routing rule \"{}\" has an invalid selector '{}'",
                        rule.name, rule.selector
                    ),
                ));
                continue;
            };
            for (seen, seen_rule, seen_container) in &canonical {
                if *seen == selector && *seen_container != rule.container {
                    errors.push(ConfigError::new(
                        file,
                        0,
                        0,
                        setting.clone(),
                        ErrorCode::PrometheusRoutingDuplicateSelector,
                        format!(
                            "routing rules \"{seen_rule}\" and \"{}\" declare the same selector {selector} for different containers ('{seen_container}' and '{}'); the order would be ambiguous",
                            rule.name, rule.container
                        ),
                    ));
                }
            }
            canonical.push((selector, rule.name.as_str(), rule.container.as_str()));
        }
    }

    // 008: observability config
    if let Some(ref ep) = cfg.metrics.otel_endpoint {
        let e = ep.trim();
        if !(e.starts_with("http://") || e.starts_with("https://")) {
            errors.push(ConfigError::new(
                file,
                0,
                0,
                "metrics.otel.endpoint",
                ErrorCode::SinkConfigInvalid,
                "OTLP endpoint must be http(s)",
            ));
        }
    }
    if let Some(ref k) = cfg.log_kafka {
        if k.brokers.is_empty() || k.brokers.iter().all(|b| b.trim().is_empty()) {
            errors.push(ConfigError::new(
                file,
                0,
                0,
                "log.kafka.brokers",
                ErrorCode::SinkConfigInvalid,
                "kafka brokers empty",
            ));
        }
    }
    if let Some(ref s) = cfg.log_syslog {
        if s.address.is_empty() || !s.address.contains(':') {
            errors.push(ConfigError::new(
                file,
                0,
                0,
                "log.syslog.address",
                ErrorCode::SinkConfigInvalid,
                "syslog address unparseable",
            ));
        }
    }
    if opts.reject_slice9_observability {
        let slice9 = cfg.metrics.otel_endpoint.is_some()
            || cfg.metrics.slow_query_enabled
            || cfg.metrics.audit_log
            || cfg.log_kafka.is_some()
            || cfg.log_syslog.is_some()
            || cfg.entrypoints.iter().any(|e| e.handler == "metrics");
        if slice9 {
            errors.push(ConfigError::new(
                file,
                0,
                0,
                "metrics",
                ErrorCode::ObservabilitySlice9Required,
                "otel/kafka/syslog/slow_query/audit/handler metrics require slice 9",
            ));
        }
    }
    if opts.reject_slice10_jobs && cfg.jobs.enabled {
        errors.push(ConfigError::new(
            file,
            0,
            0,
            "jobs.enabled",
            ErrorCode::MigrateSlice10Required,
            "jobs.enabled on requires slice 10 (migration / backup)",
        ));
    }
    validate_rollup_jobs(cfg, file, &mut errors);
    validate_clickhouse(cfg, file, &mut errors);
    if opts.reject_slice11_ui_ingest {
        let has_syslog = cfg.entrypoints.iter().any(|e| e.handler == "syslog");
        let has_kafka = !cfg.kafka_ingests.is_empty();
        if has_syslog || has_kafka {
            errors.push(ConfigError::new(
                file,
                0,
                0,
                if has_kafka {
                    "ingest.kafka"
                } else {
                    "handler.syslog"
                },
                ErrorCode::UiIngestSlice11Required,
                "UI / Kafka / syslog ingest require slice 11 (complete-product)",
            ));
        }
    }
    // Syslog bind must name target (009).
    for ep in &cfg.entrypoints {
        if ep.handler == "syslog" {
            match &ep.ingest {
                None => errors.push(ConfigError::new(
                    file,
                    0,
                    0,
                    "entrypoint.ingest",
                    ErrorCode::IngestMissingTarget,
                    format!(
                        "syslog entrypoint '{}' missing ingest {{ namespace; container; }}",
                        ep.name
                    ),
                )),
                Some(ing) if ing.namespace.is_empty() || ing.container.is_empty() => {
                    errors.push(ConfigError::new(
                        file,
                        0,
                        0,
                        "entrypoint.ingest",
                        ErrorCode::IngestMissingTarget,
                        format!(
                            "syslog entrypoint '{}' missing namespace/container",
                            ep.name
                        ),
                    ));
                }
                _ => {}
            }
        }
    }
    for k in &cfg.kafka_ingests {
        if k.brokers.is_empty() {
            errors.push(ConfigError::new(
                file,
                0,
                0,
                "ingest.kafka.brokers",
                ErrorCode::IngestKafkaNoBrokers,
                format!("ingest kafka '{}' has no brokers", k.name),
            ));
        }
        if !k.plaintext {
            match &k.tls {
                None => errors.push(ConfigError::new(
                    file,
                    0,
                    0,
                    "ingest.kafka.tls",
                    ErrorCode::TransportUndeclared,
                    format!(
                        "ingest kafka '{}' must declare tls {{…}} or plaintext;",
                        k.name
                    ),
                )),
                Some(tls) => {
                    if tls.certificate.contains("-----BEGIN") || tls.key.contains("-----BEGIN") {
                        errors.push(ConfigError::new(
                            file,
                            0,
                            0,
                            "ingest.kafka.tls",
                            ErrorCode::CertInlineForbidden,
                            format!(
                                "ingest kafka '{}': certificate material must be path refs",
                                k.name
                            ),
                        ));
                    }
                }
            }
        }
    }

    if cfg.cluster.production_profile
        && matches!(
            cfg.mongodb.rename_inventory,
            crate::model::RenameInventoryMode::LocalCatalog
        )
    {
        errors.push(ConfigError::new(
            file,
            0,
            0,
            "mongodb.rename_inventory",
            ErrorCode::BadLiteral,
            "local_catalog is not allowed when cluster.production_profile is on",
        ));
    }

    errors
}

/// The pinned rollup function set (`021` T152; FR-118).
///
/// A declaration may name a bare aggregate or `quantile(<phi>)` with
/// `0 <= phi <= 1`; `topk`/`bottomk`/`median` are not rollup aggregates.
fn rollup_function_supported(name: &str) -> bool {
    match name {
        "avg" | "sum" | "min" | "max" | "count" | "last" | "stddev" | "stdvar" => true,
        _ => match name
            .strip_prefix("quantile(")
            .and_then(|rest| rest.strip_suffix(')'))
        {
            Some(phi) => phi
                .trim()
                .parse::<f64>()
                .map(|phi| (0.0..=1.0).contains(&phi))
                .unwrap_or(false),
            None => false,
        },
    }
}


/// Validate `clickhouse { … }` (`025` T135). The block has no way to turn off
/// `fdatasync`; an out-of-range value would silently disable a trigger, so it is
/// refused here instead.
fn validate_clickhouse(cfg: &NodeConfig, file: &str, errors: &mut Vec<ConfigError>) {
    let decl = &cfg.clickhouse;
    if !decl.enabled {
        return;
    }
    let mut fail = |field: &str, message: String| {
        errors.push(ConfigError::new(
            file,
            0,
            0,
            field,
            ErrorCode::ClickhouseDeclInvalid,
            message,
        ));
    };
    if decl.index_granularity == 0 {
        fail(
            "clickhouse.index_granularity",
            "index_granularity must be >= 1".into(),
        );
    }
    if decl.max_memtable == 0 {
        fail(
            "clickhouse.max_memtable",
            "max_memtable must be > 0".into(),
        );
    }
    if decl.max_memtable_blocks == 0 {
        fail(
            "clickhouse.max_memtable_blocks",
            "max_memtable_blocks must be > 0".into(),
        );
    }
    if decl.sort_max_bytes == 0 {
        fail(
            "clickhouse.sort_max_bytes",
            "sort_max_bytes must be > 0".into(),
        );
    }
    if decl.read_result_max_bytes == 0 {
        fail(
            "clickhouse.read_result_max_bytes",
            "read_result_max_bytes must be > 0".into(),
        );
    }
    if decl.flush_interval.is_zero() {
        fail(
            "clickhouse.flush_interval",
            "flush_interval must be > 0".into(),
        );
    }
    if decl.merge_interval.is_zero() {
        fail(
            "clickhouse.merge_interval",
            "merge_interval must be > 0".into(),
        );
    }
}

/// Validate `jobs { rollup … }` declarations (`021` T152).
fn validate_rollup_jobs(cfg: &NodeConfig, file: &str, errors: &mut Vec<ConfigError>) {
    let mut names = BTreeSet::new();
    let mut resolutions: BTreeMap<(&str, &str), &str> = BTreeMap::new();
    for job in &cfg.jobs.rollups {
        let label = format!("jobs.rollup.{}", job.name);
        let mut fail = |code: ErrorCode, message: String| {
            errors.push(ConfigError::new(file, 0, 0, &label, code, message));
        };
        if job.name.is_empty() {
            fail(
                ErrorCode::RollupJobInvalid,
                "jobs rollup: a declaration needs a name".into(),
            );
        }
        if !names.insert(job.name.as_str()) {
            fail(
                ErrorCode::RollupJobInvalid,
                format!("jobs rollup '{}': the name is declared twice", job.name),
            );
        }
        if job.container.is_empty() {
            fail(
                ErrorCode::RollupJobInvalid,
                format!("jobs rollup '{}': container is required", job.name),
            );
        }
        if job.selector.trim().is_empty() {
            fail(
                ErrorCode::RollupJobInvalid,
                format!("jobs rollup '{}': selector is required", job.name),
            );
        }
        if job.interval_ms <= 0 {
            fail(
                ErrorCode::RollupJobInvalid,
                format!(
                    "jobs rollup '{}': interval must be a positive duration",
                    job.name
                ),
            );
        }
        if job.functions.is_empty() {
            fail(
                ErrorCode::RollupJobInvalid,
                format!("jobs rollup '{}': functions is required", job.name),
            );
        }
        for function in &job.functions {
            if !rollup_function_supported(function) {
                fail(
                    ErrorCode::RollupJobInvalid,
                    format!(
                        "jobs rollup '{}': function '{function}' is not in the pinned rollup set",
                        job.name
                    ),
                );
            }
        }
        if job.resolution.trim().is_empty() {
            fail(
                ErrorCode::RollupJobInvalid,
                format!("jobs rollup '{}': resolution must not be empty", job.name),
            );
        } else if let Some(other) = resolutions.insert(
            (job.container.as_str(), job.resolution.as_str()),
            job.name.as_str(),
        ) {
            fail(
                ErrorCode::RollupJobInvalid,
                format!(
                    "jobs rollup '{}': resolution '{}' is already declared for container '{}' by '{}'",
                    job.name, job.resolution, job.container, other
                ),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ClusterDecl, KeysDecl, QueryDefaults, StorageDecl};
    use std::collections::BTreeMap;
    use std::time::Duration;
    use tempfile::tempdir;

    fn bare_cfg(master_path: &str, create_if_absent: bool) -> NodeConfig {
        NodeConfig {
            node_name: "n1".into(),
            threads: None,
            drain_timeout: Duration::from_secs(30),
            log_level: "info".into(),
            log_format: "text".into(),
            admin_token_file: None,
            disable_admin: true,
            disable_admin_http: true,
            entrypoints: Vec::new(),
            buffers: BTreeMap::new(),
            cluster: ClusterDecl {
                name: Some("c".into()),
                bootstrap: true,
                topology_ladder: vec!["node".into()],
                ..ClusterDecl::default()
            },
            keys: KeysDecl {
                master_key_file: Some(master_path.into()),
                create_master_if_absent: create_if_absent,
                external_kms: None,
            },
            query_defaults: QueryDefaults::default(),
            labels: BTreeMap::new(),
            storage_data_dir: None,
            storage: StorageDecl::default(),
            limits: crate::model::EffectiveLimits::built_in(),
            query: crate::model::QueryDecl::default(),
            metrics: crate::model::MetricsDecl::defaults(),
            log_kafka: None,
            log_syslog: None,
            jobs: crate::model::JobsDecl::default(),
            kafka_ingests: Vec::new(),
            namespaces: Vec::new(),
            protocols: crate::model::ProtocolsDecl::default(),
            clickhouse: crate::model::ClickhouseDecl::default(),
            mongodb: crate::model::MongoDecl::default(),
        }
    }

    #[test]
    fn create_master_if_absent_generates_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("master.key");
        let cfg = bare_cfg(path.to_str().unwrap(), true);
        let opts = ValidateOptions {
            check_secrets_readable: true,
            require_transport: false,
            require_cluster_ports: false,
            require_master_key: true,
            reject_slice9_observability: false,
            reject_slice10_jobs: false,
            reject_slice11_ui_ingest: false,
        };
        assert!(!path.exists());
        let errors = validate(&cfg, "test.conf", &[], &opts);
        assert!(
            errors.iter().all(|e| {
                e.code != ErrorCode::MasterKeyRequired.as_str()
                    && e.code != ErrorCode::MasterKeyUnreadable.as_str()
            }),
            "{errors:?}"
        );
        assert!(path.exists());
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes.len(), 32);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn missing_master_without_flag_is_required() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("master.key");
        let cfg = bare_cfg(path.to_str().unwrap(), false);
        let opts = ValidateOptions {
            check_secrets_readable: true,
            require_transport: false,
            require_cluster_ports: false,
            require_master_key: true,
            reject_slice9_observability: false,
            reject_slice10_jobs: false,
            reject_slice11_ui_ingest: false,
        };
        let errors = validate(&cfg, "test.conf", &[], &opts);
        assert!(
            errors
                .iter()
                .any(|e| e.code == ErrorCode::MasterKeyRequired.as_str()),
            "{errors:?}"
        );
        assert!(!path.exists());
    }

    /// T245: the scan-sort and read-result budgets are validated like every
    /// other `clickhouse` budget: a zero would silently disable the refusal, so
    /// it is named at startup.
    #[test]
    fn zero_clickhouse_read_budgets_are_refused_by_name() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("master.key");
        let mut cfg = bare_cfg(path.to_str().unwrap(), true);
        cfg.clickhouse.sort_max_bytes = 0;
        cfg.clickhouse.read_result_max_bytes = 0;
        let opts = ValidateOptions {
            check_secrets_readable: true,
            require_transport: false,
            require_cluster_ports: false,
            require_master_key: true,
            reject_slice9_observability: false,
            reject_slice10_jobs: false,
            reject_slice11_ui_ingest: false,
        };
        let errors = validate(&cfg, "test.conf", &[], &opts);
        for field in [
            "clickhouse.sort_max_bytes",
            "clickhouse.read_result_max_bytes",
        ] {
            assert!(
                errors.iter().any(|e| {
                    e.code == ErrorCode::ClickhouseDeclInvalid.as_str() && e.setting == field
                }),
                "`{field}` was not refused: {errors:?}"
            );
        }
    }
}
