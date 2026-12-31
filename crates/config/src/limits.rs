//! `031` per-listener resource limits derived from [`NodeConfig`].

use std::time::Duration;

use crate::model::NodeConfig;

/// Snapshot of protocol limit knobs wired into handlers at listener install (`031` FR-021).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProtocolLimitSettings {
    pub redis_max_frame_bytes: u64,
    pub redis_idle_timeout: Duration,
    pub redis_pubsub_queue_depth: u32,
    pub postgresql_max_message_bytes: u64,
    pub postgresql_idle_timeout: Duration,
    pub clickhouse_max_body_bytes: u64,
    pub clickhouse_idle_timeout: Duration,
    pub s3_max_request_bytes: u64,
    pub s3_idle_timeout: Duration,
    pub webdav_max_request_bytes: u64,
    pub webdav_idle_timeout: Duration,
    pub cassandra_idle_timeout: Duration,
    pub cassandra_max_frame_bytes: u64,
    pub mongodb_idle_timeout: Duration,
    pub opensearch_idle_timeout: Duration,
    pub opensearch_max_body_bytes: u64,
    pub prometheus_idle_timeout: Duration,
    pub prometheus_max_request_bytes: u64,
}

impl ProtocolLimitSettings {
    pub fn from_node(cfg: &NodeConfig) -> Self {
        let p = &cfg.protocols;
        Self {
            redis_max_frame_bytes: p.redis.max_frame_bytes,
            redis_idle_timeout: p.redis.idle_timeout,
            redis_pubsub_queue_depth: p.redis.pubsub_queue_depth,
            postgresql_max_message_bytes: p.postgresql.max_message_bytes,
            postgresql_idle_timeout: p.postgresql.idle_timeout,
            clickhouse_max_body_bytes: p.clickhouse.max_body_bytes,
            clickhouse_idle_timeout: p.clickhouse.idle_timeout,
            s3_max_request_bytes: p.s3.max_request_bytes,
            s3_idle_timeout: p.s3.idle_timeout,
            webdav_max_request_bytes: p.webdav.max_request_bytes,
            webdav_idle_timeout: p.webdav.idle_timeout,
            cassandra_idle_timeout: p.cassandra.idle_timeout,
            cassandra_max_frame_bytes: p.cassandra.max_frame_bytes,
            mongodb_idle_timeout: p.mongodb.idle_timeout,
            opensearch_idle_timeout: p.opensearch.idle_timeout,
            opensearch_max_body_bytes: p.opensearch.max_body_bytes,
            prometheus_idle_timeout: p.prometheus.idle_timeout,
            prometheus_max_request_bytes: p.prometheus.max_request_bytes,
        }
    }
}