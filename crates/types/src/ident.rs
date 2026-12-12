use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub type ContainerId = Uuid;

/// Allocate a new container identity (UUID v7 — time-ordered, immutable for life).
/// Prefer [`container_id_for`] for named catalog containers so every node that
/// creates the same `(namespace, name)` resolves the same id for replication.
pub fn new_container_id() -> ContainerId {
    Uuid::now_v7()
}

/// Stable id for a named catalog container. All processes that auto-create or
/// define the same namespace and name share this id, so a leaderless put under
/// that id is readable after the coordinator dies.
pub fn container_id_for(namespace: &str, name: &str) -> ContainerId {
    Uuid::new_v5(
        &Uuid::NAMESPACE_OID,
        format!("{namespace}\0{name}").as_bytes(),
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NamespaceName(String);

impl NamespaceName {
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ContainerName(String);

impl ContainerName {
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
