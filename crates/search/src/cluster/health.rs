//! `_cluster/health` (`T181`, `T182`; `FR-OS-1301/1302/1317`).
//!
//! Health is *aggregated*, never invented: every number comes from
//! [`crate::index::health`] over each index's real shard table. This module adds
//! the cluster-wide aggregation, the `level` projection and the deadline polling
//! `wait_for_status` needs. It does not duplicate the tri-state derivation — the
//! per-index colour is exactly what the Increment-1/4 accessor already computes.

use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use spacestorage_query::CancelToken;

use crate::error::SearchError;
use crate::index::IndexEngine;

use super::cluster_name;

/// How often `wait_for_status` re-reads the shard table.
const POLL_INTERVAL: Duration = Duration::from_millis(10);
/// OpenSearch's documented default for a missing `?timeout=`.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// The `?level=` projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealthLevel {
    Cluster,
    Indices,
    Shards,
}

impl HealthLevel {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "cluster" => Some(Self::Cluster),
            "indices" => Some(Self::Indices),
            "shards" => Some(Self::Shards),
            _ => None,
        }
    }
}

/// The computed colour. There is no other source of truth.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum HealthStatus {
    Green,
    Yellow,
    Red,
}

impl HealthStatus {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "green" => Some(Self::Green),
            "yellow" => Some(Self::Yellow),
            "red" => Some(Self::Red),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Green => "green",
            Self::Yellow => "yellow",
            Self::Red => "red",
        }
    }

    /// Lower is better, which is how `wait_for_status` compares.
    pub fn rank(self) -> u8 {
        match self {
            Self::Green => 0,
            Self::Yellow => 1,
            Self::Red => 2,
        }
    }

    fn worst(self, other: HealthStatus) -> HealthStatus {
        if other.rank() > self.rank() {
            other
        } else {
            self
        }
    }
}

/// One cluster-health evaluation.
#[derive(Debug, Clone, PartialEq)]
pub struct ClusterHealth {
    pub status: HealthStatus,
    pub timed_out: bool,
    pub body: Value,
}

/// Aggregate the real shard tables of `names` into one health document.
///
/// `names` is already resolved by the caller (an index expression resolves
/// through `resolve_names`, a missing wildcard is an honest empty cluster).
pub fn compute(
    engine: &IndexEngine,
    names: &[String],
    level: HealthLevel,
) -> Result<ClusterHealth, SearchError> {
    let mut status = HealthStatus::Green;
    let mut active_primary = 0u64;
    let mut active = 0u64;
    let mut unassigned = 0u64;
    let mut total_copies = 0u64;
    let mut docs = 0u64;
    let mut indices = Map::new();
    let mut single_replicas: Option<u64> = None;

    for name in names {
        let one = engine.health(name)?;
        let one_status = one["status"]
            .as_str()
            .and_then(HealthStatus::parse)
            .unwrap_or(HealthStatus::Red);
        status = status.worst(one_status);
        let shards = one["number_of_shards"].as_u64().unwrap_or(0);
        let replicas = one["number_of_replicas"].as_u64().unwrap_or(0);
        if names.len() == 1 {
            single_replicas = Some(replicas);
        }
        active_primary += one["active_primary_shards"].as_u64().unwrap_or(0);
        active += one["active_shards"].as_u64().unwrap_or(0);
        unassigned += one["unassigned_shards"].as_u64().unwrap_or(0);
        total_copies = total_copies.saturating_add(shards.saturating_mul(1 + replicas));
        docs += one["docs"]["count"].as_u64().unwrap_or(0);

        let row = match level {
            HealthLevel::Cluster => Value::Null,
            HealthLevel::Indices => Value::String(one_status.as_str().to_string()),
            HealthLevel::Shards => {
                let mut row = one.clone();
                row["status"] = json!(one_status.as_str());
                row["active_shards_percent_as_number"] = json!(percent(
                    one["active_shards"].as_u64().unwrap_or(0),
                    shards.saturating_mul(1 + replicas),
                ));
                if let Some(shard_rows) = engine.shards_json(name)?.get("shards").cloned() {
                    row["shards"] = shard_rows;
                }
                row
            }
        };
        if !row.is_null() {
            indices.insert(name.clone(), row);
        }
    }

    let percent_as_number = percent(active, total_copies);
    let mut body = json!({
        "cluster_name": cluster_name(),
        "status": status.as_str(),
        "timed_out": false,
        "number_of_nodes": 1,
        "number_of_data_nodes": 1,
        "active_primary_shards": active_primary,
        "active_shards": active,
        "relocating_shards": 0,
        "initializing_shards": 0,
        "unassigned_shards": unassigned,
        "delayed_unassigned_shards": 0,
        "number_of_pending_tasks": 0,
        "number_of_in_flight_fetch": 0,
        "task_max_waiting_in_queue_millis": 0,
        "active_shards_percent_as_number": percent_as_number,
        "docs": { "count": docs },
    });
    if let Some(replicas) = single_replicas {
        body.as_object_mut()
            .expect("health object")
            .insert("number_of_replicas".into(), json!(replicas));
    }
    if level != HealthLevel::Cluster {
        body.as_object_mut()
            .expect("health object")
            .insert("indices".into(), Value::Object(indices));
    }
    Ok(ClusterHealth {
        status,
        timed_out: false,
        body,
    })
}

/// Percentage of `total` copies that are `active` (`100.0` when there are none).
pub fn percent(active: u64, total: u64) -> f64 {
    if total == 0 {
        100.0
    } else {
        (active as f64 / total as f64) * 100.0
    }
}

/// Evaluate once, then poll until the cluster reaches `requested` or `timeout`
/// elapses (`FR-OS-1301`). Cancellation (`_tasks/{id}/_cancel`) stops the poll
/// and reports `timed_out: true` instead of sleeping out the deadline.
///
/// The engine's allocation is synchronous in this build, so a state change can
/// only come from another connection mutating an index (open/close, replicas).
/// Polling is still the honest implementation: it re-reads the shard table and
/// never fabricates progress.
pub async fn wait_for_status(
    engine: &IndexEngine,
    names: &[String],
    level: HealthLevel,
    requested: HealthStatus,
    timeout: Duration,
    cancel: Option<&CancelToken>,
) -> Result<ClusterHealth, SearchError> {
    let deadline = Instant::now() + timeout;
    loop {
        let mut health = compute(engine, names, level)?;
        if health.status.rank() <= requested.rank() {
            health.timed_out = false;
            health.body["timed_out"] = json!(false);
            return Ok(health);
        }
        if cancel.is_some_and(CancelToken::is_cancelled) {
            health.timed_out = true;
            health.body["timed_out"] = json!(true);
            return Ok(health);
        }
        let now = Instant::now();
        if now >= deadline {
            health.timed_out = true;
            health.body["timed_out"] = json!(true);
            return Ok(health);
        }
        let remaining = deadline.saturating_duration_since(now);
        tokio::time::sleep(POLL_INTERVAL.min(remaining)).await;
    }
}

/// Render a `Duration` as the documented `30s` / `500ms` form.
pub fn format_timeout(timeout: Duration) -> String {
    let millis = timeout.as_millis();
    if millis % 1_000 == 0 {
        format!("{}s", millis / 1_000)
    } else {
        format!("{millis}ms")
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, RwLock};

    use serde_json::json;
    use tempfile::TempDir;

    use spacestorage_storage::SyncMode;
    use spacestorage_types::ContainerCatalog;

    use crate::index::IndexEngine;
    use crate::SearchOptions;

    use super::*;

    async fn engine() -> (TempDir, IndexEngine) {
        let dir = tempfile::tempdir().expect("tempdir");
        let engine = IndexEngine::open(
            SearchOptions::rooted_at(dir.path()),
            Arc::new(RwLock::new(ContainerCatalog::complete_product())),
            "testns",
            "node-health",
            SyncMode::Fdatasync,
        )
        .await
        .expect("engine opens");
        (dir, engine)
    }

    #[tokio::test]
    async fn status_is_derived_from_the_shard_table_never_a_constant() {
        let (_dir, engine) = engine().await;
        engine
            .create_index("green", &json!({ "settings": { "number_of_replicas": 0 } }))
            .await
            .expect("create green");
        engine
            .create_index("yellow", &json!({ "settings": { "number_of_replicas": 1 } }))
            .await
            .expect("create yellow");
        engine
            .create_index("red", &json!({}))
            .await
            .expect("create red");
        engine
            .close_index(&["red".to_string()])
            .expect("close red");

        let names = engine.index_names();
        let health = compute(&engine, &names, HealthLevel::Cluster).expect("health");
        assert_eq!(health.status, HealthStatus::Red);
        assert_eq!(health.body["status"], "red");

        let green = compute(&engine, &["green".to_string()], HealthLevel::Cluster).expect("health");
        assert_eq!(green.status, HealthStatus::Green);
        let yellow =
            compute(&engine, &["yellow".to_string()], HealthLevel::Cluster).expect("health");
        assert_eq!(yellow.status, HealthStatus::Yellow);
        assert_eq!(yellow.body["unassigned_shards"], 1);
        assert_eq!(yellow.body["active_primary_shards"], 1);
        let red = compute(&engine, &["red".to_string()], HealthLevel::Cluster).expect("health");
        assert_eq!(red.status, HealthStatus::Red);
        assert_eq!(red.body["active_primary_shards"], 0);
    }

    #[tokio::test]
    async fn level_indices_and_shards_project_the_same_computed_colour() {
        let (_dir, engine) = engine().await;
        engine
            .create_index("one", &json!({ "settings": { "number_of_replicas": 1 } }))
            .await
            .expect("create one");
        let names = vec!["one".to_string()];

        let indices = compute(&engine, &names, HealthLevel::Indices).expect("health");
        assert_eq!(indices.body["indices"]["one"], "yellow");

        let shards = compute(&engine, &names, HealthLevel::Shards).expect("health");
        let row = &shards.body["indices"]["one"];
        assert_eq!(row["status"], "yellow");
        assert_eq!(row["active_shards_percent_as_number"], 50.0);
        assert!(row["shards"]["0"].is_array(), "per-shard rows present");
    }

    #[tokio::test]
    async fn active_shards_percent_is_computed_per_index_and_cluster() {
        let (_dir, engine) = engine().await;
        engine
            .create_index("half", &json!({ "settings": { "number_of_replicas": 1 } }))
            .await
            .expect("create half");
        let names = vec!["half".to_string()];
        let health = compute(&engine, &names, HealthLevel::Cluster).expect("health");
        assert_eq!(health.body["active_shards_percent_as_number"], 50.0);
        assert_eq!(percent(0, 0), 100.0);
    }

    #[tokio::test]
    async fn wait_for_status_polls_until_the_deadline_then_times_out() {
        let (_dir, engine) = engine().await;
        engine
            .create_index("yellow", &json!({ "settings": { "number_of_replicas": 1 } }))
            .await
            .expect("create yellow");
        let names = vec!["yellow".to_string()];

        let started = Instant::now();
        let unmet = wait_for_status(
            &engine,
            &names,
            HealthLevel::Cluster,
            HealthStatus::Green,
            Duration::from_millis(60),
            None,
        )
        .await
        .expect("wait");
        assert!(unmet.timed_out, "yellow never reaches green");
        assert_eq!(unmet.status, HealthStatus::Yellow);
        assert!(
            started.elapsed() >= Duration::from_millis(50),
            "the deadline was actually polled, elapsed {:?}",
            started.elapsed()
        );

        let met = wait_for_status(
            &engine,
            &names,
            HealthLevel::Cluster,
            HealthStatus::Yellow,
            Duration::from_secs(5),
            None,
        )
        .await
        .expect("wait");
        assert!(!met.timed_out);
        assert_eq!(met.status, HealthStatus::Yellow);
    }

    #[tokio::test]
    async fn cancellation_stops_the_poll_instead_of_sleeping_the_deadline() {
        let (_dir, engine) = engine().await;
        engine
            .create_index("yellow", &json!({ "settings": { "number_of_replicas": 1 } }))
            .await
            .expect("create yellow");
        let names = vec!["yellow".to_string()];
        let token = CancelToken::new();
        token.cancel();
        let started = Instant::now();
        let out = wait_for_status(
            &engine,
            &names,
            HealthLevel::Cluster,
            HealthStatus::Green,
            Duration::from_secs(30),
            Some(&token),
        )
        .await
        .expect("wait");
        assert!(out.timed_out);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn timeout_formatting_matches_the_documented_forms() {
        assert_eq!(format_timeout(Duration::from_secs(30)), "30s");
        assert_eq!(format_timeout(Duration::from_millis(500)), "500ms");
    }
}
