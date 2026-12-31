//! `031` cluster production_profile, mongodb rename inventory, protocol limits.

use spacestorage_config::model::{
    DEFAULT_CLICKHOUSE_IDLE_TIMEOUT, DEFAULT_CLICKHOUSE_MAX_BODY_BYTES,
    DEFAULT_POSTGRESQL_IDLE_TIMEOUT, DEFAULT_POSTGRESQL_MAX_MESSAGE_BYTES,
    DEFAULT_REDIS_IDLE_TIMEOUT, DEFAULT_REDIS_MAX_FRAME_BYTES, DEFAULT_REDIS_PUBSUB_QUEUE_DEPTH,
    DEFAULT_S3_IDLE_TIMEOUT, DEFAULT_S3_MAX_REQUEST_BYTES, DEFAULT_WEBDAV_IDLE_TIMEOUT,
    DEFAULT_WEBDAV_MAX_REQUEST_BYTES, DEFAULT_CASSANDRA_IDLE_TIMEOUT,
    DEFAULT_MONGODB_IDLE_TIMEOUT, DEFAULT_OPENSEARCH_IDLE_TIMEOUT, RenameInventoryMode,
};
use spacestorage_config::resolve::resolve;
use spacestorage_config::validate::{ValidateOptions, validate};
use std::time::Duration;

fn parse_ok(text: &str) -> spacestorage_config::NodeConfig {
    let doc = spacestorage_config::parser::parse(text, "test.conf").expect("parse");
    resolve(&doc, "test.conf", &[]).expect("resolve")
}

#[test]
fn cluster_production_profile_round_trip_and_defaults() {
    let cfg = parse_ok(
        "node { name n; }\ncluster { bootstrap; production_profile on; allow_plaintext_internode_lab_override on; }\n",
    );
    assert!(cfg.cluster.production_profile);
    assert!(cfg.cluster.allow_plaintext_internode_lab_override);

    let lab = parse_ok("node { name n; }\ncluster { bootstrap; }\n");
    assert!(!lab.cluster.production_profile);
    assert!(!lab.cluster.allow_plaintext_internode_lab_override);
}

#[test]
fn mongodb_rename_inventory_modes() {
    let cfg = parse_ok(
        "node { name n; }\ncluster { bootstrap; }\nmongodb { rename_inventory local_catalog; }\n",
    );
    assert_eq!(cfg.mongodb.rename_inventory, RenameInventoryMode::LocalCatalog);

    let default = parse_ok("node { name n; }\ncluster { bootstrap; }\n");
    assert_eq!(
        default.mongodb.rename_inventory,
        RenameInventoryMode::Committed
    );
}

#[test]
fn production_profile_rejects_mongodb_local_catalog_rename() {
    let cfg = parse_ok(
        "node { name n; }\ncluster { bootstrap; production_profile on; }\n\
         mongodb { rename_inventory local_catalog; }\n",
    );
    let errors = validate(&cfg, "test.conf", &[], &ValidateOptions::default());
    assert!(
        errors
            .iter()
            .any(|e| e.setting.contains("mongodb.rename_inventory")),
        "expected rename_inventory validation error, got {errors:?}"
    );
}

#[test]
fn invalid_boolean_literals_are_refused_not_coerced() {
    for (name, text) in [
        ("production_profile", "cluster { bootstrap; production_profile yes; }"),
        ("controller_exclusive_data", "cluster { bootstrap; controller_exclusive_data maybe; }"),
        (
            "allow_plaintext_internode_lab_override",
            "cluster { bootstrap; allow_plaintext_internode_lab_override sometimes; }",
        ),
        ("clickhouse.enabled", "clickhouse { enabled perhaps; }"),
        ("jobs.enabled", "jobs { enabled nope; }"),
        ("metrics.audit_log", "metrics { audit_log weird; }"),
        ("metrics.slow_query.enabled", "metrics { slow_query { enabled vague; } }"),
    ] {
        let doc = spacestorage_config::parser::parse(text, "test.conf").expect("parse");
        let errors = resolve(&doc, "test.conf", &[]).expect_err(&format!(
            "{name}: invalid boolean must be refused"
        ));
        assert!(
            errors.iter().any(|e| e.code == "bad_literal"),
            "{name}: expected bad_literal, got {errors:?}"
        );
    }
    // Explicit false still parses.
    let cfg = parse_ok(
        "node { name n; }\ncluster { bootstrap; production_profile off; }\nclickhouse { enabled off; }\n",
    );
    assert!(!cfg.cluster.production_profile);
    assert!(!cfg.clickhouse.enabled);
}

#[test]
fn resource_limit_bounds_accept_process_test_values_and_refuse_disabling_bounds() {
    let ok = parse_ok(
        "node { name n; }\ncluster { bootstrap; }\n\
         protocols {\n  redis { max_frame_bytes 4KiB; idle_timeout 1s; pubsub_queue_depth 1; }\n\
           postgresql { max_message_bytes 4KiB; idle_timeout 1s; }\n\
           clickhouse { max_body_bytes 4KiB; idle_timeout 1s; }\n\
           s3 { max_request_bytes 4KiB; idle_timeout 1s; }\n\
           webdav { max_request_bytes 4KiB; idle_timeout 1s; }\n\
           cassandra { idle_timeout 1s; }\n\
           mongodb { idle_timeout 1s; }\n\
           opensearch { idle_timeout 1s; }\n}\n",
    );
    let errors = validate(&ok, "test.conf", &[], &ValidateOptions::fixtures_offline());
    assert!(
        !errors.iter().any(|e| e.setting.starts_with("protocols.")),
        "process-test limit values must validate: {errors:?}"
    );

    let bad = parse_ok(
        "node { name n; }\ncluster { bootstrap; }\n\
         protocols {\n  redis { max_frame_bytes 512; idle_timeout 0ms; pubsub_queue_depth 0; }\n\
           postgresql { max_message_bytes 0; idle_timeout 48h; }\n}\n",
    );
    let errors = validate(&bad, "test.conf", &[], &ValidateOptions::fixtures_offline());
    for setting in [
        "protocols.redis.max_frame_bytes",
        "protocols.redis.idle_timeout",
        "protocols.redis.pubsub_queue_depth",
        "protocols.postgresql.max_message_bytes",
        "protocols.postgresql.idle_timeout",
    ] {
        assert!(
            errors.iter().any(|e| e.setting == setting),
            "expected bound error for {setting}, got {errors:?}"
        );
    }
}

#[test]
fn protocol_idle_timeout_minute_units_resolve() {
    let cfg = parse_ok(
        "node { name n; }\ncluster { bootstrap; }\n\
         protocols {\n  webdav { idle_timeout 3m; }\n  s3 { idle_timeout 5m; }\n}\n",
    );
    assert_eq!(
        cfg.protocols.webdav.idle_timeout,
        Duration::from_secs(180),
        "3m must mean three minutes on idle_timeout"
    );
    assert_eq!(cfg.protocols.s3.idle_timeout, Duration::from_secs(300));
}

#[test]
fn protocol_limit_defaults_match_contract() {
    let cfg = parse_ok("node { name n; }\ncluster { bootstrap; }\n");
    assert_eq!(
        cfg.protocols.redis.max_frame_bytes,
        DEFAULT_REDIS_MAX_FRAME_BYTES
    );
    assert_eq!(cfg.protocols.redis.idle_timeout, DEFAULT_REDIS_IDLE_TIMEOUT);
    assert_eq!(
        cfg.protocols.redis.pubsub_queue_depth,
        DEFAULT_REDIS_PUBSUB_QUEUE_DEPTH
    );
    assert_eq!(
        cfg.protocols.postgresql.max_message_bytes,
        DEFAULT_POSTGRESQL_MAX_MESSAGE_BYTES
    );
    assert_eq!(
        cfg.protocols.postgresql.idle_timeout,
        DEFAULT_POSTGRESQL_IDLE_TIMEOUT
    );
    assert_eq!(
        cfg.protocols.clickhouse.max_body_bytes,
        DEFAULT_CLICKHOUSE_MAX_BODY_BYTES
    );
    assert_eq!(
        cfg.protocols.clickhouse.idle_timeout,
        DEFAULT_CLICKHOUSE_IDLE_TIMEOUT
    );
    assert_eq!(
        cfg.protocols.s3.max_request_bytes,
        DEFAULT_S3_MAX_REQUEST_BYTES
    );
    assert_eq!(cfg.protocols.s3.idle_timeout, DEFAULT_S3_IDLE_TIMEOUT);
    assert_eq!(
        cfg.protocols.webdav.max_request_bytes,
        DEFAULT_WEBDAV_MAX_REQUEST_BYTES
    );
    assert_eq!(
        cfg.protocols.webdav.idle_timeout,
        DEFAULT_WEBDAV_IDLE_TIMEOUT
    );
    assert_eq!(
        cfg.protocols.cassandra.idle_timeout,
        DEFAULT_CASSANDRA_IDLE_TIMEOUT
    );
    assert_eq!(
        cfg.protocols.mongodb.idle_timeout,
        DEFAULT_MONGODB_IDLE_TIMEOUT
    );
    assert_eq!(
        cfg.protocols.opensearch.idle_timeout,
        DEFAULT_OPENSEARCH_IDLE_TIMEOUT
    );

    let parsed = parse_ok(
        "node { name n; }\ncluster { bootstrap; }\n\
         protocols {\n  cassandra { idle_timeout 1s; }\n\
           mongodb { idle_timeout 1s; }\n\
           opensearch { idle_timeout 1s; }\n}\n",
    );
    assert_eq!(
        parsed.protocols.cassandra.idle_timeout,
        std::time::Duration::from_secs(1)
    );
    assert_eq!(
        parsed.protocols.mongodb.idle_timeout,
        std::time::Duration::from_secs(1)
    );
    assert_eq!(
        parsed.protocols.opensearch.idle_timeout,
        std::time::Duration::from_secs(1)
    );

    let prometheus = parse_ok(
        "node { name n; }\ncluster { bootstrap; }\n\
         protocols {\n  prometheus { max_request_bytes 4KiB; idle_timeout 1s; }\n}\n",
    );
    assert_eq!(prometheus.protocols.prometheus.max_request_bytes, 4096);
    assert_eq!(
        prometheus.protocols.prometheus.idle_timeout,
        std::time::Duration::from_secs(1)
    );
}