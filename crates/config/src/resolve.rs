use crate::ast::{Arg, Document, Item};
use crate::error::{ConfigError, ErrorCode};
use crate::model::{
    ClickhouseDecl, ClickhouseDurability, ClickhouseReadConsistency, ClusterDecl, DriveDecl,
    EntrypointDecl, JobsDecl, KafkaIngestDecl, KeysDecl, LogKafkaDecl, LogSyslogDecl, MetricsDecl,
    NamespaceDecl, NodeConfig, ProtocolsDecl, QueryDecl, QueryDefaults, RollupJobDecl,
    S3ProtocolDecl, StorageDecl, SyslogIngestDecl, TlsDecl, Transport,
};
use spacestorage_compat::{EffectiveLimits, Limits};
use std::collections::BTreeMap;
use std::time::Duration;

pub fn resolve(
    doc: &Document,
    file: &str,
    overrides: &[String],
) -> Result<NodeConfig, Vec<ConfigError>> {
    let mut errors = Vec::new();
    let mut cfg = NodeConfig {
        node_name: "localhost".into(),
        threads: None,
        drain_timeout: Duration::from_secs(30),
        log_level: "info".into(),
        log_format: "text".into(),
        admin_token_file: None,
        disable_admin: false,
        disable_admin_http: false,
        entrypoints: Vec::new(),
        buffers: BTreeMap::new(),
        cluster: ClusterDecl::default(),
        keys: KeysDecl::default(),
        query_defaults: QueryDefaults::default(),
        labels: BTreeMap::new(),
        storage_data_dir: None,
        storage: StorageDecl::default(),
        limits: EffectiveLimits::built_in(),
        query: QueryDecl::default(),
        metrics: MetricsDecl::defaults(),
        log_kafka: None,
        log_syslog: None,
        jobs: JobsDecl::default(),
        kafka_ingests: Vec::new(),
        namespaces: Vec::new(),
        protocols: ProtocolsDecl::default(),
        clickhouse: ClickhouseDecl::default(),
        mongodb: crate::model::MongoDecl::default(),
    };

    for item in &doc.items {
        match item {
            Item::Directive(d) if d.name == "disable" => {
                if d.args.len() != 1 {
                    errors.push(ConfigError::new(
                        file,
                        d.line,
                        d.col,
                        "disable",
                        ErrorCode::WrongArity,
                        format!("'disable' expects 1 argument(s), got {}", d.args.len()),
                    ));
                    continue;
                }
                match d.args[0].as_str().as_str() {
                    "admin" => cfg.disable_admin = true,
                    "admin-http" => cfg.disable_admin_http = true,
                    other => errors.push(ConfigError::new(
                        file,
                        d.line,
                        d.col,
                        "disable",
                        ErrorCode::BadLiteral,
                        format!("unknown disable target '{other}'"),
                    )),
                }
            }
            Item::Block(b) => match b.name.as_str() {
                "node" => {
                    for it in &b.items {
                        if let Item::Directive(d) = it {
                            if d.name == "name" {
                                if let Some(a) = d.args.first() {
                                    cfg.node_name = a.as_str();
                                }
                            } else if d.name == "labels" {
                                // nested handled below
                            } else {
                                // ignore unknown for now inside node? labels is block
                            }
                        } else if let Item::Block(lb) = it {
                            if lb.name == "labels" {
                                for lit in &lb.items {
                                    if let Item::Directive(d) = lit {
                                        if let Some(v) = d.args.first() {
                                            cfg.labels.insert(d.name.clone(), v.as_str());
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                "runtime" => {
                    for it in &b.items {
                        if let Item::Directive(d) = it {
                            match d.name.as_str() {
                                "threads" => {
                                    if let Some(Arg::Ident(s)) = d.args.first() {
                                        if s == "auto" {
                                            cfg.threads = None;
                                        }
                                    } else if let Some(Arg::Number(n)) = d.args.first() {
                                        cfg.threads = Some(*n as u32);
                                    }
                                }
                                "drain_timeout" => {
                                    if let Some(Arg::DurationMs(ms)) = d.args.first() {
                                        cfg.drain_timeout = Duration::from_millis(*ms);
                                    } else if let Some(Arg::Number(n)) = d.args.first() {
                                        // bare number as seconds
                                        cfg.drain_timeout = Duration::from_secs(*n);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                "log" => {
                    for it in &b.items {
                        match it {
                            Item::Directive(d) => match d.name.as_str() {
                                "level" => {
                                    if let Some(a) = d.args.first() {
                                        cfg.log_level = a.as_str();
                                    }
                                }
                                "format" => {
                                    if let Some(a) = d.args.first() {
                                        cfg.log_format = a.as_str();
                                    }
                                }
                                _ => {}
                            },
                            Item::Block(sb) if sb.name == "kafka" => {
                                let mut brokers = Vec::new();
                                let mut topic = String::new();
                                for sit in &sb.items {
                                    if let Item::Directive(d) = sit {
                                        match d.name.as_str() {
                                            "brokers" => {
                                                brokers = d
                                                    .args
                                                    .iter()
                                                    .map(|a| a.as_str())
                                                    .filter(|s| !s.is_empty())
                                                    .collect();
                                            }
                                            "topic" => {
                                                if let Some(a) = d.args.first() {
                                                    topic = a.as_str();
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                                cfg.log_kafka = Some(LogKafkaDecl { brokers, topic });
                            }
                            Item::Block(sb) if sb.name == "syslog" => {
                                let mut address = String::new();
                                let mut transport = "udp".into();
                                for sit in &sb.items {
                                    if let Item::Directive(d) = sit {
                                        match d.name.as_str() {
                                            "address" => {
                                                if let Some(a) = d.args.first() {
                                                    address = a.as_str();
                                                }
                                            }
                                            "transport" => {
                                                if let Some(a) = d.args.first() {
                                                    transport = a.as_str();
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                                cfg.log_syslog = Some(LogSyslogDecl { address, transport });
                            }
                            _ => {}
                        }
                    }
                }
                "metrics" => {
                    cfg.metrics = MetricsDecl::defaults();
                    for it in &b.items {
                        match it {
                            Item::Directive(d) if d.name == "audit_log" => {
                                if let Some(on) = parse_optional_bool_arg(
                                    d,
                                    "metrics.audit_log",
                                    file,
                                    &mut errors,
                                ) {
                                    cfg.metrics.audit_log = on;
                                }
                            }
                            Item::Block(sb) if sb.name == "otel" => {
                                for sit in &sb.items {
                                    if let Item::Directive(d) = sit {
                                        match d.name.as_str() {
                                            "endpoint" => {
                                                if let Some(a) = d.args.first() {
                                                    cfg.metrics.otel_endpoint = Some(a.as_str());
                                                }
                                            }
                                            "interval" => {
                                                if let Some(a) = d.args.first() {
                                                    let s = a.as_str();
                                                    if let Ok(secs) =
                                                        s.trim_end_matches('s').parse::<u64>()
                                                    {
                                                        cfg.metrics.otel_interval =
                                                            Some(Duration::from_secs(secs));
                                                    }
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                            }
                            Item::Block(sb) if sb.name == "slow_query" => {
                                for sit in &sb.items {
                                    if let Item::Directive(d) = sit {
                                        match d.name.as_str() {
                                            "enabled" => {
                                                if let Some(on) = parse_optional_bool_arg(
                                                    d,
                                                    "metrics.slow_query.enabled",
                                                    file,
                                                    &mut errors,
                                                ) {
                                                    cfg.metrics.slow_query_enabled = on;
                                                }
                                            }
                                            "threshold" => {
                                                if let Some(a) = d.args.first() {
                                                    let s = a.as_str();
                                                    if let Ok(secs) =
                                                        s.trim_end_matches('s').parse::<u64>()
                                                    {
                                                        cfg.metrics.slow_query_threshold =
                                                            Duration::from_secs(secs.max(1));
                                                    } else if let Some(Arg::Number(n)) =
                                                        d.args.first()
                                                    {
                                                        cfg.metrics.slow_query_threshold =
                                                            Duration::from_secs(*n);
                                                    }
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                "admin" => {
                    for it in &b.items {
                        if let Item::Directive(d) = it {
                            if d.name == "token_file" {
                                if let Some(a) = d.args.first() {
                                    cfg.admin_token_file = Some(a.as_str());
                                }
                            }
                        }
                    }
                }
                "entrypoint" => {
                    let mut ep = EntrypointDecl {
                        name: b.args.first().map(|a| a.as_str()).unwrap_or_default(),
                        address: "127.0.0.1".into(),
                        port: 0,
                        handler: String::new(),
                        transport: Transport::Undeclared,
                        tls: None,
                        ingest: None,
                    };
                    let mut handler_count = 0u32;
                    for it in &b.items {
                        match it {
                            Item::Directive(d) => match d.name.as_str() {
                                "address" => {
                                    if let Some(a) = d.args.first() {
                                        ep.address = a.as_str();
                                    }
                                }
                                "port" => {
                                    if let Some(Arg::Number(n)) = d.args.first() {
                                        ep.port = *n as u16;
                                    }
                                }
                                "handler" => {
                                    handler_count += 1;
                                    if let Some(a) = d.args.first() {
                                        // `opensearch` is an input alias for the
                                        // one `elasticsearch` handler (023
                                        // FR-OS-009/FR-OS-012): no second listener.
                                        let name = a.as_str();
                                        ep.handler = if name == "opensearch" {
                                            "elasticsearch".to_owned()
                                        } else {
                                            name
                                        };
                                    }
                                }
                                "plaintext" => {
                                    ep.transport = Transport::Plaintext;
                                }
                                _ => {}
                            },
                            Item::Block(tb) if tb.name == "tls" => {
                                ep.transport = Transport::Tls;
                                let mut cert = None;
                                let mut key = None;
                                for tit in &tb.items {
                                    if let Item::Directive(d) = tit {
                                        match d.name.as_str() {
                                            "certificate" => {
                                                cert = d.args.first().map(|a| a.as_str())
                                            }
                                            "key" => key = d.args.first().map(|a| a.as_str()),
                                            _ => {}
                                        }
                                    }
                                }
                                if let (Some(c), Some(k)) = (cert, key) {
                                    ep.tls = Some(TlsDecl {
                                        certificate: c,
                                        key: k,
                                    });
                                }
                            }
                            Item::Block(ib) if ib.name == "ingest" => {
                                let mut ns = String::new();
                                let mut container = String::new();
                                let mut type_name = "log_stream".into();
                                for iit in &ib.items {
                                    if let Item::Directive(d) = iit {
                                        match d.name.as_str() {
                                            "namespace" => {
                                                if let Some(a) = d.args.first() {
                                                    ns = a.as_str();
                                                }
                                            }
                                            "container" => {
                                                if let Some(a) = d.args.first() {
                                                    container = a.as_str();
                                                }
                                            }
                                            "type" => {
                                                if let Some(a) = d.args.first() {
                                                    type_name = a.as_str();
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                                ep.ingest = Some(SyslogIngestDecl {
                                    namespace: ns,
                                    container,
                                    type_name,
                                });
                            }
                            _ => {}
                        }
                    }
                    if ep.name.is_empty() {
                        ep.name = format!("{}@{}:{}", ep.handler, ep.address, ep.port);
                    }
                    if handler_count > 1 {
                        errors.push(ConfigError::new(
                            file,
                            b.line,
                            b.col,
                            "entrypoint.handler",
                            ErrorCode::EntrypointMultipleHandlers,
                            format!("entrypoint '{}' declares more than one handler", ep.name),
                        ));
                    }
                    cfg.entrypoints.push(ep);
                }
                "buffers" => {
                    for it in &b.items {
                        if let Item::Directive(d) = it {
                            let size = match d.args.first() {
                                Some(Arg::Size(n)) => *n,
                                Some(Arg::Number(n)) => *n,
                                _ => 0,
                            };
                            cfg.buffers.insert(d.name.clone(), size);
                        }
                    }
                }
                "cluster" => {
                    for it in &b.items {
                        match it {
                            Item::Directive(d) => {
                                match d.name.as_str() {
                                    "name" => {
                                        cfg.cluster.name = d.args.first().map(|a| a.as_str());
                                    }
                                    "bootstrap" => cfg.cluster.bootstrap = true,
                                    "topology_ladder" => {
                                        cfg.cluster.topology_ladder =
                                            d.args.iter().map(|a| a.as_str()).collect();
                                    }
                                    "quorum_domain" => {
                                        cfg.cluster.quorum_domain =
                                            d.args.first().map(|a| a.as_str());
                                    }
                                    "master_key_file" => {
                                        cfg.cluster.master_key_file =
                                            d.args.first().map(|a| a.as_str());
                                    }
                                    "token_file" => {
                                        cfg.cluster.token_file = d.args.first().map(|a| a.as_str());
                                    }
                                    "join" => {
                                        // Flag: `join;` → Some(""); optional arg preserved.
                                        cfg.cluster.join = Some(
                                            d.args.first().map(|a| a.as_str()).unwrap_or_default(),
                                        );
                                    }
                                    "join_token_file" => {
                                        cfg.cluster.join_token_file =
                                            d.args.first().map(|a| a.as_str());
                                    }
                                    "admin_login" => {
                                        cfg.cluster.admin_login =
                                            d.args.first().map(|a| a.as_str());
                                    }
                                    "admin_password_file" => {
                                        cfg.cluster.admin_password_file =
                                            d.args.first().map(|a| a.as_str());
                                    }
                                    "product_version" => match d.args.first() {
                                        Some(Arg::Number(0)) => {
                                            errors.push(ConfigError::new(
                                                file,
                                                d.line,
                                                d.col,
                                                "cluster.product_version",
                                                ErrorCode::ProductVersionZero,
                                                "product_version_zero",
                                            ));
                                        }
                                        Some(Arg::Number(n)) => {
                                            cfg.cluster.product_version = Some(*n as u16);
                                        }
                                        _ => {}
                                    },
                                    "controller_exclusive_data" => {
                                        if let Some(on) = parse_bool_arg(
                                            d,
                                            "cluster.controller_exclusive_data",
                                            file,
                                            &mut errors,
                                        ) {
                                            cfg.cluster.controller_exclusive_data = on;
                                        }
                                    }
                                    "starter_namespace" => {
                                        cfg.cluster.starter_namespace =
                                            d.args.first().map(|a| a.as_str());
                                    }
                                    "production_profile" => {
                                        if let Some(on) = parse_bool_arg(
                                            d,
                                            "cluster.production_profile",
                                            file,
                                            &mut errors,
                                        ) {
                                            cfg.cluster.production_profile = on;
                                        }
                                    }
                                    "allow_plaintext_internode_lab_override" => {
                                        if let Some(on) = parse_bool_arg(
                                            d,
                                            "cluster.allow_plaintext_internode_lab_override",
                                            file,
                                            &mut errors,
                                        ) {
                                            cfg.cluster.allow_plaintext_internode_lab_override =
                                                on;
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            Item::Block(sb) if sb.name == "seeds" || sb.name == "peers" => {
                                let mut seed = crate::model::SeedDecl::default();
                                for sit in &sb.items {
                                    if let Item::Directive(sd) = sit {
                                        match sd.name.as_str() {
                                            "name" => {
                                                seed.name = sd
                                                    .args
                                                    .first()
                                                    .map(|a| a.as_str())
                                                    .unwrap_or_default();
                                            }
                                            "address" => {
                                                seed.address = sd
                                                    .args
                                                    .first()
                                                    .map(|a| a.as_str())
                                                    .unwrap_or_default();
                                            }
                                            "port" => {
                                                if let Some(Arg::Number(n)) = sd.args.first() {
                                                    seed.port = *n as u16;
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                                if !seed.address.is_empty() && seed.port != 0 {
                                    cfg.cluster.seeds.push(seed);
                                }
                            }
                            Item::Block(sb) if sb.name == "raft" => {
                                for sit in &sb.items {
                                    if let Item::Directive(sd) = sit {
                                        match sd.name.as_str() {
                                            "heartbeat" => {
                                                if let Some(Arg::DurationMs(ms)) = sd.args.first() {
                                                    cfg.cluster.raft.heartbeat =
                                                        Duration::from_millis(*ms);
                                                } else if let Some(Arg::Number(n)) = sd.args.first()
                                                {
                                                    cfg.cluster.raft.heartbeat =
                                                        Duration::from_millis(*n);
                                                }
                                            }
                                            "election_timeout" => {
                                                if let Some(Arg::DurationMs(ms)) = sd.args.first() {
                                                    cfg.cluster.raft.election_timeout =
                                                        Duration::from_millis(*ms);
                                                } else if let Some(Arg::Number(n)) = sd.args.first()
                                                {
                                                    cfg.cluster.raft.election_timeout =
                                                        Duration::from_secs(*n);
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                            }
                            Item::Block(_) => {}
                        }
                    }
                    // Validate raft timeouts after cluster block.
                    if cfg.cluster.raft.heartbeat.is_zero()
                        || cfg.cluster.raft.election_timeout.is_zero()
                        || cfg.cluster.raft.election_timeout <= cfg.cluster.raft.heartbeat
                    {
                        errors.push(ConfigError::new(
                            file,
                            b.line,
                            b.col,
                            "cluster.raft",
                            ErrorCode::RaftTimeoutInvalid,
                            "election_timeout must be > heartbeat and both must be > 0",
                        ));
                    }
                    if cfg.cluster.controller_exclusive_data {
                        // First-binary / without controlplane-ops: refuse at validate.
                        #[cfg(not(feature = "controlplane-ops"))]
                        {
                            errors.push(ConfigError::new(
                                file,
                                b.line,
                                b.col,
                                "cluster.controller_exclusive_data",
                                ErrorCode::Slice7Required,
                                "controller_exclusive_data on requires controlplane-ops (slice 7)",
                            ));
                        }
                    }
                }
                "protocols" => {
                    for it in &b.items {
                        if let Item::Block(pb) = it {
                            if pb.name == "s3" {
                                let mut s3 = S3ProtocolDecl::default();
                                for pit in &pb.items {
                                    if let Item::Directive(d) = pit {
                                        match d.name.as_str() {
                                            "virtual_host_suffix" => {
                                                s3.virtual_host_suffix =
                                                    d.args.first().map(|a| a.as_str());
                                            }
                                            "region" => {
                                                if let Some(a) = d.args.first() {
                                                    s3.region = a.as_str();
                                                }
                                            }
                                            "multipart_idle" => {
                                                if let Some(Arg::DurationMs(ms)) = d.args.first() {
                                                    s3.multipart_idle = Duration::from_millis(*ms);
                                                }
                                            }
                                            "multipart_min_part" => {
                                                if let Some(Arg::Size(n)) = d.args.first() {
                                                    s3.multipart_min_part = *n;
                                                }
                                            }
                                            "multipart_max_parts" => {
                                                if let Some(Arg::Number(n)) = d.args.first() {
                                                    s3.multipart_max_parts = *n as u32;
                                                }
                                            }
                                            "max_request_bytes" => {
                                                if let Some(Arg::Size(n) | Arg::Number(n)) =
                                                    d.args.first()
                                                {
                                                    s3.max_request_bytes = *n;
                                                }
                                            }
                                            "idle_timeout" => {
                                                if let Some(dur) = d
                                                    .args
                                                    .first()
                                                    .and_then(duration_from_protocol_idle_arg)
                                                {
                                                    s3.idle_timeout = dur;
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                                cfg.protocols.s3 = s3;
                            } else if pb.name == "redis" {
                                let mut redis = crate::model::RedisProtocolConfig::default();
                                for pit in &pb.items {
                                    if let Item::Directive(d) = pit {
                                        match d.name.as_str() {
                                            "max_block" => match d.args.first() {
                                                Some(Arg::DurationMs(ms)) => {
                                                    redis.max_block =
                                                        Some(Duration::from_millis(*ms));
                                                }
                                                Some(Arg::Number(n)) => {
                                                    redis.max_block = Some(Duration::from_secs(*n));
                                                }
                                                Some(arg) => {
                                                    let s = arg.as_str();
                                                    if s.starts_with('-') {
                                                        redis.max_block_negative = true;
                                                    }
                                                }
                                                None => {}
                                            },
                                            "max_frame_bytes" => {
                                                if let Some(Arg::Size(n) | Arg::Number(n)) =
                                                    d.args.first()
                                                {
                                                    redis.max_frame_bytes = *n;
                                                }
                                            }
                                            "idle_timeout" => {
                                                if let Some(dur) = d
                                                    .args
                                                    .first()
                                                    .and_then(duration_from_protocol_idle_arg)
                                                {
                                                    redis.idle_timeout = dur;
                                                }
                                            }
                                            "pubsub_queue_depth" => {
                                                if let Some(Arg::Number(n)) = d.args.first() {
                                                    match u32::try_from(*n) {
                                                        Ok(depth) => {
                                                            redis.pubsub_queue_depth = depth;
                                                        }
                                                        Err(_) => errors.push(ConfigError::new(
                                                            file,
                                                            d.line,
                                                            d.col,
                                                            "protocols.redis.pubsub_queue_depth",
                                                            ErrorCode::BadLiteral,
                                                            format!(
                                                                "pubsub_queue_depth {n} exceeds u32"
                                                            ),
                                                        )),
                                                    }
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                                cfg.protocols.redis = redis;
                            } else if pb.name == "postgresql" {
                                let mut postgresql =
                                    crate::model::PostgresqlProtocolDecl::default();
                                for pit in &pb.items {
                                    if let Item::Directive(d) = pit {
                                        match d.name.as_str() {
                                            "max_message_bytes" => {
                                                if let Some(Arg::Size(n) | Arg::Number(n)) =
                                                    d.args.first()
                                                {
                                                    postgresql.max_message_bytes = *n;
                                                }
                                            }
                                            "idle_timeout" => {
                                                if let Some(dur) = d
                                                    .args
                                                    .first()
                                                    .and_then(duration_from_protocol_idle_arg)
                                                {
                                                    postgresql.idle_timeout = dur;
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                                cfg.protocols.postgresql = postgresql;
                            } else if pb.name == "clickhouse" {
                                let mut ch = crate::model::ClickHouseProtocolDecl::default();
                                for pit in &pb.items {
                                    if let Item::Directive(d) = pit {
                                        match d.name.as_str() {
                                            "max_body_bytes" => {
                                                if let Some(Arg::Size(n) | Arg::Number(n)) =
                                                    d.args.first()
                                                {
                                                    ch.max_body_bytes = *n;
                                                }
                                            }
                                            "idle_timeout" => {
                                                if let Some(dur) = d
                                                    .args
                                                    .first()
                                                    .and_then(duration_from_protocol_idle_arg)
                                                {
                                                    ch.idle_timeout = dur;
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                                cfg.protocols.clickhouse = ch;
                            } else if pb.name == "webdav" {
                                let mut webdav = crate::model::WebDavProtocolDecl::default();
                                for pit in &pb.items {
                                    if let Item::Directive(d) = pit {
                                        match d.name.as_str() {
                                            "realm" => {
                                                if let Some(a) = d.args.first() {
                                                    webdav.realm = a.as_str();
                                                }
                                            }
                                            "lock_timeout_default" => match d.args.first() {
                                                Some(Arg::DurationMs(ms)) => {
                                                    webdav.lock_timeout_default =
                                                        Duration::from_millis(*ms);
                                                }
                                                Some(Arg::Number(n)) => {
                                                    webdav.lock_timeout_default =
                                                        Duration::from_secs(*n);
                                                }
                                                _ => {}
                                            },
                                            "lock_timeout_max" => match d.args.first() {
                                                Some(Arg::DurationMs(ms)) => {
                                                    webdav.lock_timeout_max =
                                                        Duration::from_millis(*ms);
                                                }
                                                Some(Arg::Number(n)) => {
                                                    webdav.lock_timeout_max =
                                                        Duration::from_secs(*n);
                                                }
                                                _ => {}
                                            },
                                            "propfind_cap" => {
                                                if let Some(Arg::Number(n)) = d.args.first() {
                                                    webdav.propfind_cap = *n;
                                                }
                                            }
                                            "locks_container" => {
                                                if let Some(a) = d.args.first() {
                                                    webdav.locks_container = a.as_str();
                                                }
                                            }
                                            "max_request_bytes" => {
                                                if let Some(Arg::Size(n) | Arg::Number(n)) =
                                                    d.args.first()
                                                {
                                                    webdav.max_request_bytes = *n;
                                                }
                                            }
                                            "idle_timeout" => {
                                                if let Some(dur) = d
                                                    .args
                                                    .first()
                                                    .and_then(duration_from_protocol_idle_arg)
                                                {
                                                    webdav.idle_timeout = dur;
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                                cfg.protocols.webdav = webdav;
                            } else if pb.name == "prometheus" {
                                // `021` FR-117: `routing { default_container …;
                                // rule "<name>" { container …; selector …; } }`
                                let mut prometheus =
                                    crate::model::PrometheusProtocolDecl::default();
                                for pit in &pb.items {
                                    if let Item::Directive(d) = pit {
                                        match d.name.as_str() {
                                            "idle_timeout" => {
                                                if let Some(dur) = d
                                                    .args
                                                    .first()
                                                    .and_then(duration_from_protocol_idle_arg)
                                                {
                                                    prometheus.idle_timeout = dur;
                                                }
                                            }
                                            "max_request_bytes" => {
                                                if let Some(Arg::Size(n) | Arg::Number(n)) =
                                                    d.args.first()
                                                {
                                                    prometheus.max_request_bytes = *n;
                                                }
                                            }
                                            _ => {}
                                        }
                                        continue;
                                    }
                                    let Item::Block(rb) = pit else {
                                        continue;
                                    };
                                    if rb.name != "routing" {
                                        continue;
                                    }
                                    for rit in &rb.items {
                                        match rit {
                                            Item::Directive(d) if d.name == "default_container" => {
                                                if prometheus.routing.default_container.is_some() {
                                                    prometheus.routing.default_repeated = true;
                                                }
                                                if let Some(arg) = d.args.first() {
                                                    prometheus.routing.default_container =
                                                        Some(arg.as_str());
                                                }
                                            }
                                            Item::Block(rule) if rule.name == "rule" => {
                                                let mut decl =
                                                    crate::model::PrometheusRoutingRuleDecl {
                                                        name: rule
                                                            .args
                                                            .first()
                                                            .map(|arg| arg.as_str())
                                                            .unwrap_or_default(),
                                                        ..Default::default()
                                                    };
                                                for x in &rule.items {
                                                    let Item::Directive(d) = x else {
                                                        continue;
                                                    };
                                                    match d.name.as_str() {
                                                        "container" => {
                                                            decl.container = d
                                                                .args
                                                                .first()
                                                                .map(|arg| arg.as_str())
                                                                .unwrap_or_default();
                                                        }
                                                        "selector" => {
                                                            decl.selector = d
                                                                .args
                                                                .first()
                                                                .map(|arg| arg.as_str())
                                                                .unwrap_or_default();
                                                        }
                                                        _ => {}
                                                    }
                                                }
                                                // Declaration order is preserved.
                                                prometheus.routing.rules.push(decl);
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                                cfg.protocols.prometheus = prometheus;
                            } else if pb.name == "opensearch" || pb.name == "elasticsearch" {
                                // Both spellings resolve to the same protocol
                                // family and the one `elasticsearch` handler
                                // (023 FR-OS-009/FR-OS-012).
                                let mut opensearch =
                                    crate::model::OpenSearchProtocolDecl::default();
                                for pit in &pb.items {
                                    if let Item::Directive(d) = pit {
                                        match d.name.as_str() {
                                            "handler" => {
                                                if let Some(a) = d.args.first() {
                                                    opensearch.handler = a.as_str();
                                                }
                                            }
                                            "idle_timeout" => {
                                                if let Some(dur) = d
                                                    .args
                                                    .first()
                                                    .and_then(duration_from_protocol_idle_arg)
                                                {
                                                    opensearch.idle_timeout = dur;
                                                }
                                            }
                                            "max_body_bytes" => {
                                                if let Some(Arg::Size(n) | Arg::Number(n)) =
                                                    d.args.first()
                                                {
                                                    opensearch.max_body_bytes = *n;
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                                cfg.protocols.opensearch = opensearch;
                            } else if pb.name == "cassandra" {
                                let mut cassandra =
                                    crate::model::CassandraProtocolDecl::default();
                                for pit in &pb.items {
                                    if let Item::Directive(d) = pit {
                                        if d.name == "idle_timeout" {
                                            if let Some(dur) = d
                                                .args
                                                .first()
                                                .and_then(duration_from_protocol_idle_arg)
                                            {
                                                cassandra.idle_timeout = dur;
                                            }
                                        } else if d.name == "max_frame_bytes" {
                                            if let Some(Arg::Size(n) | Arg::Number(n)) =
                                                d.args.first()
                                            {
                                                cassandra.max_frame_bytes = *n;
                                            }
                                        }
                                    }
                                }
                                cfg.protocols.cassandra = cassandra;
                            } else if pb.name == "mongodb" {
                                let mut mongodb = crate::model::MongodbProtocolDecl::default();
                                for pit in &pb.items {
                                    if let Item::Directive(d) = pit {
                                        if d.name == "idle_timeout" {
                                            if let Some(dur) = d
                                                .args
                                                .first()
                                                .and_then(duration_from_protocol_idle_arg)
                                            {
                                                mongodb.idle_timeout = dur;
                                            }
                                        }
                                    }
                                }
                                cfg.protocols.mongodb = mongodb;
                            } else {
                                // An unrecognised protocol block names itself
                                // instead of being silently dropped
                                // (023 FR-OS-010/FR-OS-1720).
                                errors.push(ConfigError::new(
                                    file,
                                    pb.line,
                                    pb.col,
                                    format!("protocols.{}", pb.name),
                                    ErrorCode::UnknownProtocolBlock,
                                    format!("unknown protocol block '{}'", pb.name),
                                ));
                            }
                        }
                    }
                }
                "limits" => {
                    let mut lim = Limits::default();
                    for it in &b.items {
                        if let Item::Directive(d) = it {
                            let size_or_num = |args: &[Arg]| -> Result<Option<u64>, ()> {
                                match args.first() {
                                    Some(Arg::Size(n)) | Some(Arg::Number(n)) => Ok(Some(*n)),
                                    Some(Arg::Ident(_)) | Some(Arg::String(_)) => Err(()),
                                    _ => Ok(None),
                                }
                            };
                            match d.name.as_str() {
                                "max_key" => match size_or_num(&d.args) {
                                    Ok(Some(n)) => lim.max_key = n,
                                    Err(()) => errors.push(ConfigError::new(
                                        file,
                                        d.line,
                                        d.col,
                                        "limits.max_key",
                                        ErrorCode::LimitsUnknownUnit,
                                        "limits_unknown_unit",
                                    )),
                                    Ok(None) => {}
                                },
                                "max_value" => match size_or_num(&d.args) {
                                    Ok(Some(n)) => lim.max_value = n,
                                    Err(()) => errors.push(ConfigError::new(
                                        file,
                                        d.line,
                                        d.col,
                                        "limits.max_value",
                                        ErrorCode::LimitsUnknownUnit,
                                        "limits_unknown_unit",
                                    )),
                                    Ok(None) => {}
                                },
                                "max_query_text" => match size_or_num(&d.args) {
                                    Ok(Some(n)) => lim.max_query_text = n,
                                    Err(()) => errors.push(ConfigError::new(
                                        file,
                                        d.line,
                                        d.col,
                                        "limits.max_query_text",
                                        ErrorCode::LimitsUnknownUnit,
                                        "limits_unknown_unit",
                                    )),
                                    Ok(None) => {}
                                },
                                "max_result" => match size_or_num(&d.args) {
                                    Ok(Some(n)) => lim.max_result = n,
                                    Err(()) => errors.push(ConfigError::new(
                                        file,
                                        d.line,
                                        d.col,
                                        "limits.max_result",
                                        ErrorCode::LimitsUnknownUnit,
                                        "limits_unknown_unit",
                                    )),
                                    Ok(None) => {}
                                },
                                "max_connections_per_entrypoint" => {
                                    if let Some(Arg::Number(n)) = d.args.first() {
                                        lim.max_connections_per_entrypoint = *n as u32;
                                    }
                                }
                                "max_connections_per_principal" => {
                                    if let Some(Arg::Number(n)) = d.args.first() {
                                        lim.max_connections_per_principal = *n as u32;
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    if let Err(e) = lim.validate_nonzero() {
                        let knob = match &e {
                            spacestorage_compat::CompatError::LimitsZero { knob } => knob.clone(),
                            _ => "limits".into(),
                        };
                        errors.push(ConfigError::new(
                            file,
                            b.line,
                            b.col,
                            format!("limits.{knob}"),
                            ErrorCode::LimitsZero,
                            format!("limits_zero{{knob:{knob}}}"),
                        ));
                    }
                    cfg.limits = EffectiveLimits::configured(lim);
                }
                "query" => {
                    for it in &b.items {
                        if let Item::Directive(d) = it {
                            match d.name.as_str() {
                                "max_concurrent_per_node" => {
                                    if let Some(Arg::Number(n)) = d.args.first() {
                                        cfg.query.max_concurrent_per_node = Some(*n as u32);
                                    }
                                }
                                "max_concurrent_per_namespace" => {
                                    if let Some(Arg::Number(n)) = d.args.first() {
                                        cfg.query.max_concurrent_per_namespace = Some(*n as u32);
                                    }
                                }
                                "max_memory" => {
                                    if let Some(Arg::Size(n)) = d.args.first() {
                                        cfg.query.max_memory = Some(*n);
                                    } else if let Some(Arg::Number(n)) = d.args.first() {
                                        cfg.query.max_memory = Some(*n);
                                    }
                                }
                                "spill" => {
                                    match d.args.first().map(|a| a.as_str().to_ascii_lowercase()) {
                                        Some(s) if s == "on" || s == "true" => {
                                            cfg.query.spill = Some(true);
                                        }
                                        Some(s) if s == "off" || s == "false" => {
                                            cfg.query.spill = Some(false);
                                        }
                                        None if d.args.is_empty() => {
                                            cfg.query.spill = Some(true);
                                        }
                                        Some(_) => {
                                            errors.push(ConfigError::new(
                                                file,
                                                d.line,
                                                d.col,
                                                "query.spill",
                                                ErrorCode::QuerySpillUnknown,
                                                "query_spill_unknown",
                                            ));
                                        }
                                        None => {}
                                    }
                                }
                                "default_concurrency" => {
                                    if let Some(Arg::Number(n)) = d.args.first() {
                                        cfg.query.default_concurrency = Some(*n as u16);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                "keys" => {
                    for it in &b.items {
                        match it {
                            Item::Directive(d) => match d.name.as_str() {
                                "master_key_file" => {
                                    cfg.keys.master_key_file = d.args.first().map(|a| a.as_str());
                                }
                                "create_master_if_absent" => {
                                    cfg.keys.create_master_if_absent = true;
                                }
                                "keyring_file" => {
                                    errors.push(ConfigError::new(
                                        file,
                                        d.line,
                                        d.col,
                                        "keys.keyring_file",
                                        ErrorCode::KeyringRemoved,
                                        "keys { keyring_file } removed; use master_key_file",
                                    ));
                                }
                                _ => {}
                            },
                            Item::Block(inner) if inner.name == "external_kms" => {
                                let mut endpoint = String::new();
                                let mut key_name = String::new();
                                let mut token = String::new();
                                for sit in &inner.items {
                                    if let Item::Directive(sd) = sit {
                                        match sd.name.as_str() {
                                            "endpoint" => {
                                                if let Some(a) = sd.args.first() {
                                                    endpoint = a.as_str();
                                                }
                                            }
                                            "key_name" => {
                                                if let Some(a) = sd.args.first() {
                                                    key_name = a.as_str();
                                                }
                                            }
                                            "token" => {
                                                if let Some(a) = sd.args.first() {
                                                    token = a.as_str();
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                                cfg.keys.external_kms = Some(crate::model::ExternalKmsDecl {
                                    endpoint,
                                    key_name,
                                    token,
                                });
                            }
                            _ => {}
                        }
                    }
                }
                "query_defaults" => {
                    for it in &b.items {
                        if let Item::Directive(d) = it {
                            match d.name.as_str() {
                                "write_quorum" => {
                                    if let Some(a) = d.args.first() {
                                        cfg.query_defaults.write_quorum = a.as_str();
                                    }
                                }
                                "read_quorum" => {
                                    if let Some(a) = d.args.first() {
                                        cfg.query_defaults.read_quorum = a.as_str();
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                "mongodb" => {
                    for it in &b.items {
                        if let Item::Directive(d) = it {
                            if d.name == "rename_inventory" {
                                if let Some(arg) = d.args.first() {
                                    cfg.mongodb.rename_inventory = match arg.as_str().as_str() {
                                        "committed" => crate::model::RenameInventoryMode::Committed,
                                        "local_catalog" => {
                                            crate::model::RenameInventoryMode::LocalCatalog
                                        }
                                        _ => {
                                            errors.push(ConfigError::new(
                                                file,
                                                d.line,
                                                d.col,
                                                "mongodb.rename_inventory",
                                                ErrorCode::Syntax,
                                                "rename_inventory must be committed or local_catalog",
                                            ));
                                            cfg.mongodb.rename_inventory
                                        }
                                    };
                                }
                            }
                        }
                    }
                }
                "clickhouse" => {
                    // `025`: strict block. Every key is documented in quickstart
                    // §8; anything else is refused at startup, never silently
                    // ignored.
                    for it in &b.items {
                        let Item::Directive(d) = it else {
                            errors.push(ConfigError::new(
                                file,
                                b.line,
                                b.col,
                                "clickhouse",
                                ErrorCode::UnknownDirective,
                                "clickhouse takes directives only, not nested blocks",
                            ));
                            continue;
                        };
                        match d.name.as_str() {
                            "enabled" => {
                                if let Some(on) =
                                    parse_bool_arg(d, "clickhouse.enabled", file, &mut errors)
                                {
                                    cfg.clickhouse.enabled = on;
                                }
                            }
                            "wal_path" => {
                                cfg.clickhouse.wal_path = d.args.first().map(|a| a.as_str());
                            }
                            "merge_interval" => {
                                cfg.clickhouse.merge_interval =
                                    duration_arg(d.args.first()).unwrap_or(Duration::from_secs(5));
                            }
                            "flush_interval" => {
                                cfg.clickhouse.flush_interval =
                                    duration_arg(d.args.first()).unwrap_or(Duration::from_secs(1));
                            }
                            "index_granularity" => {
                                if let Some(Arg::Number(n)) = d.args.first() {
                                    if (1..=1_048_576).contains(n) {
                                        cfg.clickhouse.index_granularity = *n as u32;
                                    } else {
                                        errors.push(ConfigError::new(
                                            file,
                                            d.line,
                                            d.col,
                                            "clickhouse.index_granularity",
                                            ErrorCode::BufferOutOfRange,
                                            "index_granularity must be 1..=1048576",
                                        ));
                                    }
                                } else {
                                    errors.push(ConfigError::new(
                                        file,
                                        d.line,
                                        d.col,
                                        "clickhouse.index_granularity",
                                        ErrorCode::BadLiteral,
                                        "index_granularity expects an integer",
                                    ));
                                }
                            }
                            "max_memtable" | "max_memtable_bytes" => {
                                match d.args.first() {
                                    Some(Arg::Size(n)) | Some(Arg::Number(n)) => {
                                        cfg.clickhouse.max_memtable = *n;
                                    }
                                    _ => errors.push(ConfigError::new(
                                        file,
                                        d.line,
                                        d.col,
                                        "clickhouse.max_memtable",
                                        ErrorCode::BadLiteral,
                                        "max_memtable expects a size",
                                    )),
                                }
                            }
                            "max_memtable_blocks" => {
                                if let Some(Arg::Number(n)) = d.args.first() {
                                    cfg.clickhouse.max_memtable_blocks = *n;
                                } else {
                                    errors.push(ConfigError::new(
                                        file,
                                        d.line,
                                        d.col,
                                        "clickhouse.max_memtable_blocks",
                                        ErrorCode::BadLiteral,
                                        "max_memtable_blocks expects an integer",
                                    ));
                                }
                            }
                            "sort_max_bytes" => {
                                match d.args.first() {
                                    Some(Arg::Size(n)) | Some(Arg::Number(n)) => {
                                        cfg.clickhouse.sort_max_bytes = *n;
                                    }
                                    _ => errors.push(ConfigError::new(
                                        file,
                                        d.line,
                                        d.col,
                                        "clickhouse.sort_max_bytes",
                                        ErrorCode::BadLiteral,
                                        "sort_max_bytes expects a size",
                                    )),
                                }
                            }
                            "read_result_max_bytes" => {
                                match d.args.first() {
                                    Some(Arg::Size(n)) | Some(Arg::Number(n)) => {
                                        cfg.clickhouse.read_result_max_bytes = *n;
                                    }
                                    _ => errors.push(ConfigError::new(
                                        file,
                                        d.line,
                                        d.col,
                                        "clickhouse.read_result_max_bytes",
                                        ErrorCode::BadLiteral,
                                        "read_result_max_bytes expects a size",
                                    )),
                                }
                            }
                            "durability" => {
                                match d.args.first().map(|a| a.as_str()) {
                                    Some(value) if value.eq_ignore_ascii_case("per_block") => {
                                        cfg.clickhouse.durability = ClickhouseDurability::PerBlock;
                                    }
                                    Some(value)
                                        if value.eq_ignore_ascii_case("per_statement") =>
                                    {
                                        cfg.clickhouse.durability =
                                            ClickhouseDurability::PerStatement;
                                    }
                                    other => errors.push(ConfigError::new(
                                        file,
                                        d.line,
                                        d.col,
                                        "clickhouse.durability",
                                        ErrorCode::BadLiteral,
                                        format!(
                                            "durability must be per_block or per_statement, got {}",
                                            other.unwrap_or_default()
                                        ),
                                    )),
                                }
                            }
                            "read_consistency" => {
                                match d.args.first().map(|a| a.as_str()) {
                                    Some(value) if value.eq_ignore_ascii_case("local") => {
                                        cfg.clickhouse.read_consistency =
                                            ClickhouseReadConsistency::Local;
                                    }
                                    Some(value) if value.eq_ignore_ascii_case("quorum") => {
                                        cfg.clickhouse.read_consistency =
                                            ClickhouseReadConsistency::Quorum;
                                    }
                                    Some(value)
                                        if value.eq_ignore_ascii_case("current_replica") =>
                                    {
                                        cfg.clickhouse.read_consistency =
                                            ClickhouseReadConsistency::CurrentReplica;
                                    }
                                    other => errors.push(ConfigError::new(
                                        file,
                                        d.line,
                                        d.col,
                                        "clickhouse.read_consistency",
                                        ErrorCode::BadLiteral,
                                        format!(
                                            "read_consistency must be local, quorum or current_replica, got {}",
                                            other.unwrap_or_default()
                                        ),
                                    )),
                                }
                            }
                            _ => errors.push(ConfigError::new(
                                file,
                                d.line,
                                d.col,
                                format!("clickhouse.{}", d.name),
                                ErrorCode::UnknownDirective,
                                format!("unknown clickhouse key '{}'", d.name),
                            )),
                        }
                    }
                }
                "storage" => {
                    for it in &b.items {
                        match it {
                            Item::Directive(d) => match d.name.as_str() {
                                "data_dir" => {
                                    cfg.storage_data_dir = d.args.first().map(|a| a.as_str());
                                }
                                "sync" => {
                                    cfg.storage.sync = d.args.first().map(|a| a.as_str());
                                }
                                "gc_grace" => {
                                    if let Some(Arg::DurationMs(ms)) = d.args.first() {
                                        cfg.storage.gc_grace_ms = Some(*ms);
                                    }
                                }
                                "wal_segment" => {
                                    if let Some(Arg::Size(n)) = d.args.first() {
                                        cfg.storage.wal_segment_bytes = Some(*n);
                                    } else if let Some(Arg::Number(n)) = d.args.first() {
                                        cfg.storage.wal_segment_bytes = Some(*n);
                                    }
                                }
                                _ => {}
                            },
                            Item::Block(sb) if sb.name == "group_commit" => {
                                for git in &sb.items {
                                    if let Item::Directive(d) = git {
                                        match d.name.as_str() {
                                            "max_wait" => {
                                                if let Some(Arg::DurationMs(ms)) = d.args.first() {
                                                    cfg.storage.group_commit_max_wait_ms =
                                                        Some(*ms);
                                                }
                                            }
                                            "max_bytes" => {
                                                if let Some(Arg::Size(n)) = d.args.first() {
                                                    cfg.storage.group_commit_max_bytes = Some(*n);
                                                } else if let Some(Arg::Number(n)) = d.args.first()
                                                {
                                                    cfg.storage.group_commit_max_bytes = Some(*n);
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                            }
                            Item::Block(sb) if sb.name == "drive" => {
                                let mut id = String::new();
                                let mut path = String::new();
                                for dit in &sb.items {
                                    if let Item::Directive(d) = dit {
                                        match d.name.as_str() {
                                            "id" | "name" => {
                                                id = d
                                                    .args
                                                    .first()
                                                    .map(|a| a.as_str())
                                                    .unwrap_or_default();
                                            }
                                            "path" => {
                                                path = d
                                                    .args
                                                    .first()
                                                    .map(|a| a.as_str())
                                                    .unwrap_or_default();
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                                // drive "name" { path … } — name may be block arg
                                if id.is_empty() {
                                    if let Some(Arg::Ident(n)) = sb.args.first() {
                                        id = n.clone();
                                    } else if let Some(a) = sb.args.first() {
                                        id = a.as_str();
                                    }
                                }
                                if !path.is_empty() {
                                    if id.is_empty() {
                                        id = format!("drive{}", cfg.storage.drives.len());
                                    }
                                    cfg.storage.drives.push(DriveDecl { id, path });
                                }
                            }
                            _ => {}
                        }
                    }
                }
                "namespace" => {
                    let name = b.args.first().map(|a| a.as_str()).unwrap_or_default();
                    let mut quota_declared = false;
                    for item in &b.items {
                        if let Item::Directive(d) = item {
                            if matches!(d.name.as_str(), "private_metrics" | "private_logs") {
                                if d.args.first().is_some_and(|a| a.as_str() == "on") {
                                    errors.push(ConfigError::new(
                                        file,
                                        d.line,
                                        d.col,
                                        format!("namespace.{name}.{}", d.name),
                                        ErrorCode::ObservabilityRequired,
                                        "ObservabilityRequired",
                                    ));
                                }
                            }
                        }
                        if let Item::Block(inner) = item {
                            if inner.name == "quota" {
                                quota_declared = true;
                                for quota in &inner.items {
                                    if let Item::Directive(d) = quota {
                                        if d.args.iter().any(|arg| arg.as_str().starts_with('-')) {
                                            errors.push(ConfigError::new(
                                                file,
                                                d.line,
                                                d.col,
                                                format!("namespace.{name}.quota.{}", d.name),
                                                ErrorCode::QuotaNegative,
                                                "QuotaNegative",
                                            ));
                                        }
                                    }
                                }
                                #[cfg(not(feature = "tenancy-quotas"))]
                                if !inner.items.iter().any(|item| {
                                    matches!(item, Item::Directive(d) if d.args.iter().any(|arg| arg.as_str().starts_with('-')))
                                }) {
                                    errors.push(ConfigError::new(
                                        file,
                                        inner.line,
                                        inner.col,
                                        format!("namespace.{name}.quota"),
                                        ErrorCode::Slice7Required,
                                        "quota block requires tenancy-quotas (slice 7)",
                                    ));
                                }
                            }
                        }
                    }
                    cfg.namespaces.push(NamespaceDecl {
                        name,
                        quota_declared,
                    });
                }
                "container" => {
                    let cname = b.args.first().map(|a| a.as_str()).unwrap_or_default();
                    for item in &b.items {
                        if let Item::Block(inner) = item {
                            if inner.name != "encryption" {
                                continue;
                            }
                            for enc_item in &inner.items {
                                if let Item::Directive(d) = enc_item {
                                    if d.name == "key" {
                                        if let Some(key) = d.args.first() {
                                            let key = key.as_str();
                                            if !key.is_empty() {
                                                errors.push(ConfigError::new(
                                                    file,
                                                    d.line,
                                                    d.col,
                                                    format!("container.{cname}.encryption.key"),
                                                    ErrorCode::KeyMaterialForbidden,
                                                    "KeyMaterialForbidden",
                                                ));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                // reserved foreign blocks accepted for first-binary fixtures / later features
                "labels" | "memory" | "replication" | "types" => {}
                "ingest" => {
                    // `ingest kafka NAME { … }` — block name is ingest, first arg may be "kafka"
                    let kind = b.args.first().map(|a| a.as_str()).unwrap_or_default();
                    if kind == "kafka" {
                        let mut decl = KafkaIngestDecl {
                            name: b.args.get(1).map(|a| a.as_str()).unwrap_or_default(),
                            ..KafkaIngestDecl::default()
                        };
                        for it in &b.items {
                            match it {
                                Item::Directive(d) => match d.name.as_str() {
                                    "namespace" => {
                                        if let Some(a) = d.args.first() {
                                            decl.namespace = a.as_str();
                                        }
                                    }
                                    "container" => {
                                        if let Some(a) = d.args.first() {
                                            decl.container = a.as_str();
                                        }
                                    }
                                    "type" => {
                                        if let Some(a) = d.args.first() {
                                            decl.type_name = a.as_str();
                                        }
                                    }
                                    "format" => {
                                        if let Some(a) = d.args.first() {
                                            decl.format = a.as_str();
                                        }
                                    }
                                    "brokers" => {
                                        if let Some(a) = d.args.first() {
                                            decl.brokers.push(a.as_str());
                                        }
                                    }
                                    "topic" => {
                                        if let Some(a) = d.args.first() {
                                            decl.topic = a.as_str();
                                        }
                                    }
                                    "group" => {
                                        if let Some(a) = d.args.first() {
                                            decl.group = a.as_str();
                                        }
                                    }
                                    "plaintext" => {
                                        decl.plaintext = true;
                                        decl.tls = None;
                                    }
                                    _ => {}
                                },
                                Item::Block(tb) if tb.name == "tls" => {
                                    decl.plaintext = false;
                                    let mut cert = None;
                                    let mut key = None;
                                    for it in &tb.items {
                                        if let Item::Directive(d) = it {
                                            match d.name.as_str() {
                                                "certificate" => {
                                                    cert = d.args.first().map(|a| a.as_str())
                                                }
                                                "key" => key = d.args.first().map(|a| a.as_str()),
                                                _ => {}
                                            }
                                        }
                                    }
                                    if let (Some(c), Some(k)) = (cert, key) {
                                        decl.tls = Some(TlsDecl {
                                            certificate: c,
                                            key: k,
                                        });
                                    }
                                }
                                _ => {}
                            }
                        }
                        cfg.kafka_ingests.push(decl);
                    }
                }
                "jobs" => {
                    cfg.jobs = JobsDecl::default();
                    // Slice-10 compile default: enabled on when migration-backup feature is selected
                    // at process start; config can still flip explicitly.
                    #[cfg(feature = "migration-backup")]
                    {
                        cfg.jobs.enabled = true;
                    }
                    for it in &b.items {
                        match it {
                            Item::Directive(d) => match d.name.as_str() {
                                "enabled" => {
                                    if let Some(on) = parse_optional_bool_arg(
                                        d,
                                        "jobs.enabled",
                                        file,
                                        &mut errors,
                                    ) {
                                        cfg.jobs.enabled = on;
                                    }
                                }
                                "catchup_concurrency" => {
                                    if let Some(Arg::Number(n)) = d.args.first() {
                                        cfg.jobs.catchup_concurrency = (*n).max(1) as u32;
                                    } else if let Some(a) = d.args.first() {
                                        if let Ok(n) = a.as_str().parse::<u32>() {
                                            cfg.jobs.catchup_concurrency = n.max(1);
                                        }
                                    }
                                }
                                _ => {}
                            },
                            Item::Block(rb) if rb.name == "rollup" => {
                                let mut decl = RollupJobDecl {
                                    name: rb.args.first().map(|a| a.as_str()).unwrap_or_default(),
                                    container: String::new(),
                                    selector: String::new(),
                                    interval_ms: 0,
                                    functions: Vec::new(),
                                    resolution: String::new(),
                                };
                                for item in &rb.items {
                                    let Item::Directive(d) = item else {
                                        continue;
                                    };
                                    match d.name.as_str() {
                                        "container" => {
                                            decl.container = d
                                                .args
                                                .first()
                                                .map(|a| a.as_str())
                                                .unwrap_or_default();
                                        }
                                        "selector" => {
                                            decl.selector = d
                                                .args
                                                .first()
                                                .map(|a| a.as_str())
                                                .unwrap_or_default();
                                        }
                                        "interval" => match d.args.first() {
                                            Some(Arg::DurationMs(ms)) => {
                                                decl.interval_ms = *ms as i64;
                                            }
                                            Some(arg) => {
                                                decl.interval_ms =
                                                    parse_duration_ms(&arg.as_str()).unwrap_or(0);
                                            }
                                            None => {}
                                        },
                                        "functions" => {
                                            for arg in &d.args {
                                                decl.functions.extend(
                                                    arg.as_str()
                                                        .split(',')
                                                        .map(str::trim)
                                                        .filter(|name| !name.is_empty())
                                                        .map(str::to_string),
                                                );
                                            }
                                        }
                                        "resolution" => {
                                            decl.resolution = d
                                                .args
                                                .first()
                                                .map(|a| a.as_str())
                                                .unwrap_or_default();
                                        }
                                        _ => {}
                                    }
                                }
                                if decl.resolution.is_empty() && decl.interval_ms > 0 {
                                    decl.resolution = interval_label(decl.interval_ms);
                                }
                                cfg.jobs.rollups.push(decl);
                            }
                            Item::Block(_) => {}
                        }
                    }
                }
                other => {
                    errors.push(ConfigError::new(
                        file,
                        b.line,
                        b.col,
                        other,
                        ErrorCode::UnknownDirective,
                        format!("unknown directive '{other}' at {file}:{}:{}", b.line, b.col),
                    ));
                }
            },
            Item::Directive(d) => {
                errors.push(ConfigError::new(
                    file,
                    d.line,
                    d.col,
                    &d.name,
                    ErrorCode::UnknownDirective,
                    format!(
                        "unknown directive '{}' at {file}:{}:{}",
                        d.name, d.line, d.col
                    ),
                ));
            }
        }
    }

    // Apply --set overrides (dotted.path=value)
    for ov in overrides {
        if let Some((k, v)) = ov.split_once('=') {
            match k {
                "runtime.threads" => {
                    if v == "auto" {
                        cfg.threads = None;
                    } else if let Ok(n) = v.parse::<u32>() {
                        cfg.threads = Some(n);
                    }
                }
                "runtime.drain_timeout" => {
                    if let Ok(secs) = v.trim_end_matches('s').parse::<u64>() {
                        cfg.drain_timeout = Duration::from_secs(secs);
                    }
                }
                "log.level" => cfg.log_level = v.to_string(),
                other if other.starts_with("buffers.") => {
                    let name = &other["buffers.".len()..];
                    if let Ok(n) = parse_size_override(v) {
                        cfg.buffers.insert(name.to_string(), n);
                    }
                }
                _ => {}
            }
        }
    }

    // Default topology ladder [az]
    if cfg.cluster.topology_ladder.is_empty() && cfg.cluster.name.is_some() {
        cfg.cluster.topology_ladder = vec!["az".into()];
    }

    if errors.is_empty() {
        Ok(cfg)
    } else {
        Err(errors)
    }
}

fn parse_size_override(v: &str) -> Result<u64, ()> {
    let v = v.trim();
    if let Some(n) = v.strip_suffix(['m', 'M']) {
        return Ok(n.parse::<u64>().map_err(|_| ())? * 1024 * 1024);
    }
    if let Some(n) = v.strip_suffix(['k', 'K']) {
        return Ok(n.parse::<u64>().map_err(|_| ())? * 1024);
    }
    if let Some(n) = v.strip_suffix(['g', 'G']) {
        return Ok(n.parse::<u64>().map_err(|_| ())? * 1024 * 1024 * 1024);
    }
    v.parse().map_err(|_| ())
}

/// The canonical `resolution` label value for an interval (`021` T152).
///
/// Whole minutes/hours/days render as Prometheus durations; anything else stays
/// in milliseconds, so the value is deterministic and never empty.
fn interval_label(ms: i64) -> String {
    const SECOND: i64 = 1_000;
    const MINUTE: i64 = 60 * SECOND;
    const HOUR: i64 = 60 * MINUTE;
    const DAY: i64 = 24 * HOUR;
    for (unit, text) in [(DAY, "d"), (HOUR, "h"), (MINUTE, "m")] {
        if ms % unit == 0 {
            return format!("{}{}", ms / unit, text);
        }
    }
    if ms % SECOND == 0 {
        return format!("{}s", ms / SECOND);
    }
    format!("{ms}ms")
}

/// Map a protocol `idle_timeout` directive argument to a wall-clock duration.
///
/// Bare `Nm` lexes as mebibytes for buffer/size keys; on `idle_timeout` the same
/// token means **minutes** (`3m` → 3 minutes).
pub fn duration_from_protocol_idle_arg(arg: &Arg) -> Option<Duration> {
    match arg {
        Arg::DurationMs(ms) => Some(Duration::from_millis(*ms)),
        Arg::Number(n) => Some(Duration::from_secs(*n)),
        Arg::Size(n) => {
            let minutes = n / (1024 * 1024);
            Some(Duration::from_secs(minutes.saturating_mul(60)))
        }
        _ => None,
    }
}

/// Parse a quoted duration (`"5m"`, `"300s"`, `"1h"`, `"500ms"`) for rollup
/// intervals (`021` T152).
///
/// The lexer reads a bare `5m` as a size, so a rollup interval that needs
/// minutes is written as a string. A bare `500ms`, `30s` or `1h` already
/// lexes as a duration and never reaches this helper.
fn parse_duration_ms(text: &str) -> Option<i64> {
    let text = text.trim();
    let (digits, unit) = if let Some(digits) = text.strip_suffix("ms") {
        (digits, 1i64)
    } else if let Some(digits) = text.strip_suffix('s') {
        (digits, 1_000)
    } else if let Some(digits) = text.strip_suffix('m') {
        (digits, 60_000)
    } else if let Some(digits) = text.strip_suffix('h') {
        (digits, 3_600_000)
    } else if let Some(digits) = text.strip_suffix('d') {
        (digits, 86_400_000)
    } else {
        (text, 1)
    };
    let value = digits.parse::<i64>().ok()?;
    Some(value.saturating_mul(unit))
}

/// Parse a strict boolean literal (`on`/`off`, `true`/`false`, `1`/`0`).
fn parse_bool_literal(arg: &Arg) -> Option<bool> {
    match arg.as_str().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" => Some(true),
        "off" | "false" | "0" => Some(false),
        _ => None,
    }
}

/// A boolean directive where a bare flag means `on` and any other literal must
/// be a recognised boolean. Invalid literals are reported, never coerced.
fn parse_bool_arg(
    d: &crate::ast::Directive,
    setting: &str,
    file: &str,
    errors: &mut Vec<ConfigError>,
) -> Option<bool> {
    match d.args.first() {
        None => Some(true),
        Some(arg) => match parse_bool_literal(arg) {
            Some(value) => Some(value),
            None => {
                errors.push(ConfigError::new(
                    file,
                    d.line,
                    d.col,
                    setting,
                    ErrorCode::BadLiteral,
                    format!(
                        "invalid boolean literal '{}': expected on/off/true/false/1/0",
                        arg.as_str()
                    ),
                ));
                None
            }
        },
    }
}

/// A boolean directive that keeps its prior/default value when no argument is
/// present, and errors on an unrecognised literal when one is.
fn parse_optional_bool_arg(
    d: &crate::ast::Directive,
    setting: &str,
    file: &str,
    errors: &mut Vec<ConfigError>,
) -> Option<bool> {
    let arg = d.args.first()?;
    match parse_bool_literal(arg) {
        Some(value) => Some(value),
        None => {
            errors.push(ConfigError::new(
                file,
                d.line,
                d.col,
                setting,
                ErrorCode::BadLiteral,
                format!(
                    "invalid boolean literal '{}': expected on/off/true/false/1/0",
                    arg.as_str()
                ),
            ));
            None
        }
    }
}

/// A duration directive: `5s`/`500ms` arrive as `DurationMs`, a bare number as
/// seconds. Used by the `025` `clickhouse { }` block.
fn duration_arg(arg: Option<&Arg>) -> Option<Duration> {
    match arg {
        Some(Arg::DurationMs(ms)) => Some(Duration::from_millis(*ms)),
        Some(Arg::Number(seconds)) => Some(Duration::from_secs(*seconds)),
        _ => None,
    }
}

#[cfg(test)]
mod clickhouse_resolve_tests {
    use super::*;

    fn resolve_text(text: &str) -> Result<NodeConfig, Vec<ConfigError>> {
        let doc = crate::parser::parse(text, "test.conf").expect("config parses");
        resolve(&doc, "test.conf", &[])
    }

    /// T038: an unknown key inside `clickhouse { }` is refused, not ignored.
    #[test]
    fn unknown_clickhouse_key_is_refused() {
        let errors = resolve_text("clickhouse {\n  wal_path /tmp/wal;\n  bogus_key 1;\n}\n")
            .expect_err("unknown key must be refused");
        assert!(
            errors.iter().any(|error| {
                error.code == ErrorCode::UnknownDirective.as_str()
                    && error.setting == "clickhouse.bogus_key"
            }),
            "{errors:?}"
        );
    }

    /// Every documented key parses and overrides its default.
    #[test]
    fn clickhouse_block_overrides_defaults() {
        let cfg = resolve_text(
            "clickhouse {\n  enabled off;\n  wal_path /tmp/wal;\n  merge_interval 7s;\n  flush_interval 2s;\n  index_granularity 4096;\n  max_memtable 128MiB;\n  max_memtable_blocks 32;\n  sort_max_bytes 48MiB;\n  read_result_max_bytes 24MiB;\n  durability per_statement;\n  read_consistency quorum;\n}\n",
        )
        .expect("documented keys parse");
        assert!(!cfg.clickhouse.enabled);
        assert_eq!(cfg.clickhouse.wal_path.as_deref(), Some("/tmp/wal"));
        assert_eq!(cfg.clickhouse.merge_interval, Duration::from_secs(7));
        assert_eq!(cfg.clickhouse.flush_interval, Duration::from_secs(2));
        assert_eq!(cfg.clickhouse.index_granularity, 4096);
        assert_eq!(cfg.clickhouse.max_memtable, 128 * 1024 * 1024);
        assert_eq!(cfg.clickhouse.max_memtable_blocks, 32);
        assert_eq!(cfg.clickhouse.sort_max_bytes, 48 * 1024 * 1024);
        assert_eq!(cfg.clickhouse.read_result_max_bytes, 24 * 1024 * 1024);
        assert_eq!(cfg.clickhouse.durability, ClickhouseDurability::PerStatement);
        assert_eq!(
            cfg.clickhouse.read_consistency,
            ClickhouseReadConsistency::Quorum
        );
    }
}
