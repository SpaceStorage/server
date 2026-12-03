//! `_tasks`, `_tasks/{id}` and `_tasks/{id}/_cancel` (`T186`;
//! `FR-OS-1307/1315`).
//!
//! A task exists because a request is really running: [`crate::router`]'s HTTP
//! dispatch registers a handle before the route executes and drops it after, and
//! the handle owns a [`CancelToken`] the route can poll. `_tasks/{id}/_cancel`
//! flips that token, so a cancellable route (for example `_cluster/health`
//! waiting on `wait_for_status`) stops instead of running to its deadline.
//!
//! No row is synthesised: an empty registry returns an empty `tasks` object.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use parking_lot::Mutex;
use serde_json::{json, Map, Value};

use spacestorage_query::CancelToken;

/// One running piece of work.
#[derive(Debug)]
struct TaskEntry {
    id: String,
    action: String,
    description: String,
    start_millis: u64,
    started: Instant,
    cancellable: bool,
    token: CancelToken,
    cancelled: bool,
}

impl TaskEntry {
    fn row(&self, node_id: &str) -> Value {
        json!({
            "node": node_id,
            "id": self.id,
            "type": "transport",
            "action": self.action,
            "start_time_in_millis": self.start_millis,
            "running_time_in_nanos": self.started.elapsed().as_nanos() as u64,
            "cancellable": self.cancellable,
            "cancelled": self.cancelled,
            "description": self.description,
            "headers": {},
        })
    }
}

/// The in-process registry. One per engine, shared by every connection.
#[derive(Debug)]
pub struct TaskRegistry {
    node_id: String,
    next_id: AtomicU64,
    tasks: Mutex<BTreeMap<String, TaskEntry>>,
}

impl TaskRegistry {
    pub fn new(node_id: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            node_id: node_id.into(),
            next_id: AtomicU64::new(1),
            tasks: Mutex::new(BTreeMap::new()),
        })
    }

    pub fn node_id(&self) -> &str {
        &self.node_id
    }

    /// Register a running task. The returned handle deregisters on drop.
    pub fn register(
        self: &Arc<Self>,
        action: impl Into<String>,
        description: impl Into<String>,
    ) -> TaskHandle {
        let counter = self.next_id.fetch_add(1, Ordering::Relaxed);
        let id = format!("{}:{}", self.node_id, counter);
        let token = CancelToken::new();
        let entry = TaskEntry {
            id: id.clone(),
            action: action.into(),
            description: description.into(),
            start_millis: super::epoch_millis(),
            started: Instant::now(),
            cancellable: true,
            token: token.clone(),
            cancelled: false,
        };
        self.tasks.lock().insert(id.clone(), entry);
        TaskHandle {
            registry: Arc::clone(self),
            id,
            token,
        }
    }

    /// `GET /_tasks` rows, optionally filtered by `?actions=`.
    pub fn list(&self, actions: Option<&str>) -> Vec<Value> {
        let filters: Option<Vec<String>> = actions.map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(str::to_string)
                .collect()
        });
        let tasks = self.tasks.lock();
        tasks
            .values()
            .filter(|entry| match &filters {
                None => true,
                Some(filters) => filters.iter().any(|filter| action_matches(filter, &entry.action)),
            })
            .map(|entry| entry.row(&self.node_id))
            .collect()
    }

    /// `GET /_tasks/{id}` — `None` when the id is not running.
    pub fn get(&self, id: &str) -> Option<Value> {
        self.tasks
            .lock()
            .get(id)
            .map(|entry| entry.row(&self.node_id))
    }

    /// `POST /_tasks/{id}/_cancel` — `None` when the id is not running.
    pub fn cancel(&self, id: &str) -> Option<Value> {
        let mut tasks = self.tasks.lock();
        let entry = tasks.get_mut(id)?;
        entry.token.cancel();
        entry.cancelled = true;
        Some(entry.row(&self.node_id))
    }

    /// The `{"nodes": {...}}` envelope both `_tasks` routes return.
    pub fn document(&self, tasks: Vec<Value>) -> Value {
        let mut map = Map::new();
        for row in tasks {
            let id = row["id"].as_str().unwrap_or_default().to_string();
            map.insert(id, row);
        }
        json!({
            "nodes": {
                self.node_id.clone(): {
                    "name": self.node_id,
                    "transport_address": "127.0.0.1:9300",
                    "host": "127.0.0.1",
                    "ip": "127.0.0.1",
                    "roles": ["data", "ingest", "master"],
                    "attributes": {},
                    "tasks": map,
                },
            }
        })
    }
}

/// Match `_tasks?actions=` against a real action string. A trailing `*` is a
/// prefix match, matching the documented wildcard filtering.
fn action_matches(filter: &str, action: &str) -> bool {
    match filter.strip_suffix('*') {
        Some(prefix) => action.starts_with(prefix),
        None => filter == action,
    }
}

/// A running task; dropping it removes the row from the registry.
pub struct TaskHandle {
    registry: Arc<TaskRegistry>,
    id: String,
    token: CancelToken,
}

impl TaskHandle {
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The token the route polls so `_cancel` stops it.
    pub fn token(&self) -> &CancelToken {
        &self.token
    }
}

impl Drop for TaskHandle {
    fn drop(&mut self) {
        self.registry.tasks.lock().remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_registered_task_is_visible_and_removed_on_drop() {
        let registry = TaskRegistry::new("node-tasks");
        let handle = registry.register("SEARCH", "/_search");
        let id = handle.id().to_string();
        let rows = registry.list(None);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["action"], "SEARCH");
        assert_eq!(rows[0]["cancellable"], true);
        assert!(registry.get(&id).is_some());
        drop(handle);
        assert!(registry.list(None).is_empty());
        assert!(registry.get(&id).is_none());
    }

    #[test]
    fn cancel_flips_the_token_the_route_polls() {
        let registry = TaskRegistry::new("node-tasks");
        let handle = registry.register("CLUSTER/HEALTH", "/_cluster/health");
        let token = handle.token().clone();
        assert!(!token.is_cancelled());
        let row = registry.cancel(handle.id()).expect("running task");
        assert_eq!(row["cancelled"], true);
        assert!(token.is_cancelled());
        assert!(registry.cancel("node-tasks:404").is_none());
    }

    #[test]
    fn action_filters_use_real_prefixes() {
        let registry = TaskRegistry::new("node-tasks");
        let _search = registry.register("SEARCH", "/_search");
        let _health = registry.register("CLUSTER/HEALTH", "/_cluster/health");
        assert_eq!(registry.list(Some("SEARCH")).len(), 1);
        assert_eq!(registry.list(Some("CLUSTER*")).len(), 1);
        assert_eq!(registry.list(Some("SEARCH,CLUSTER*")).len(), 2);
        assert_eq!(registry.list(Some("MISSING")).len(), 0);
    }

    #[test]
    fn the_document_envelope_names_the_real_node() {
        let registry = TaskRegistry::new("node-tasks");
        let handle = registry.register("SEARCH", "/_search");
        let document = registry.document(registry.list(None));
        let node = &document["nodes"]["node-tasks"];
        assert_eq!(node["name"], "node-tasks");
        assert!(node["tasks"].get(handle.id()).is_some());
    }
}
