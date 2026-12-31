//! Query options — isolation, concurrency, partial, async (005).

use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum IsolationLevel {
    #[default]
    ReadCommitted,
    Snapshot,
}

impl IsolationLevel {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_uppercase().as_str() {
            "READ COMMITTED" | "READ_COMMITTED" | "RC" => Ok(Self::ReadCommitted),
            "SNAPSHOT" | "REPEATABLE READ" | "REPEATABLE_READ" => Ok(Self::Snapshot),
            "SERIALIZABLE" => Err("serializable_refused".into()),
            other => Err(format!("unknown_isolation:{other}")),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadCommitted => "READ COMMITTED",
            Self::Snapshot => "SNAPSHOT",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Concurrency {
    Sequential,
    Parallel { degree: u16 },
}

impl Default for Concurrency {
    fn default() -> Self {
        Self::Sequential
    }
}

impl Concurrency {
    pub fn degree(self) -> u16 {
        match self {
            Self::Sequential => 1,
            Self::Parallel { degree } => degree.max(1),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Sourced<T> {
    BuiltIn(T),
    Configured(T),
    Session(T),
    Query(T),
}

impl<T> Sourced<T> {
    pub fn value(&self) -> &T {
        match self {
            Self::BuiltIn(v) | Self::Configured(v) | Self::Session(v) | Self::Query(v) => v,
        }
    }

    pub fn into_value(self) -> T {
        match self {
            Self::BuiltIn(v) | Self::Configured(v) | Self::Session(v) | Self::Query(v) => v,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryOptions {
    pub timeout: Sourced<Duration>,
    pub quorum_write: Sourced<String>,
    pub quorum_read: Sourced<String>,
    pub isolation: Sourced<IsolationLevel>,
    pub concurrency: Sourced<Concurrency>,
    pub partial_ok: Sourced<bool>,
    pub async_job: Sourced<bool>,
    /// Recorded when default quorum was clamped.
    pub quorum_clamped: bool,
    /// Authenticated principal for tenancy role/policy checks (`007`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    /// Explicit authenticated cluster-admin grant (`031` FR-017). The principal
    /// login string itself never grants privilege.
    #[serde(default)]
    pub cluster_admin: bool,
    /// `T158`: the statement text the caller executed, carried to the columnar
    /// engine so `system.query_log`/`system.processes` report the real query.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_text: Option<String>,
    /// `025` W4 (`FR-CH-126/237`): the effective `014` verb bits the caller
    /// holds. A distributed coordinator forwards exactly these bits to a shard;
    /// a shard refuses the read when `READ` is absent and never invents broader
    /// privilege. `None` means the documented compatibility identity, whose
    /// implicit tenant grant is `Verb::IMPLICIT_TENANT`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grants: Option<u16>,
    /// `025` W4 `FR-CH-138`: whether this execution is the caller's initial
    /// statement or a shard fragment of a distributed one. Only initial rows
    /// (`true`) are billed, so a two-shard query is accounted once per caller
    /// and never once per shard. `None` means the documented initial default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_query: Option<bool>,
    /// `030` T061: client idempotency token carried from `SET LOCAL` into each
    /// commit request. Consumed after a successful write; no replay/conflict
    /// behavior is implemented in phase 5.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency: Option<spacestorage_types::IdempotencyToken>,
}

impl Default for QueryOptions {
    fn default() -> Self {
        Self {
            timeout: Sourced::BuiltIn(Duration::from_secs(30)),
            quorum_write: Sourced::BuiltIn("TWO".into()),
            quorum_read: Sourced::BuiltIn("ONE".into()),
            isolation: Sourced::BuiltIn(IsolationLevel::ReadCommitted),
            concurrency: Sourced::BuiltIn(Concurrency::Sequential),
            partial_ok: Sourced::BuiltIn(false),
            async_job: Sourced::BuiltIn(false),
            quorum_clamped: false,
            principal: None,
            cluster_admin: false,
            query_text: None,
            grants: None,
            initial_query: None,
            idempotency: None,
        }
    }
}
