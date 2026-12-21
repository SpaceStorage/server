//! Data streams, rollover, ISM/ILM policies and the single lifecycle executor
//! (`T153`–`T161`; FR-OS-1001…1012, 213; constitution XII).
//!
//! Every lifecycle definition is a durable registry row in the reserved
//! `.os-lifecycle` metadata container, exactly like `.os-repositories` and
//! `.os-templates`: never a search index, excluded from `load_from_catalog`, and
//! reloaded before any index is opened. The engine keeps the decoded rows in
//! [`LifecycleState`]; the rows are the source of truth across restarts.
//!
//! Row scheme:
//!
//! | key | body |
//! |---|---|
//! | `data_stream/{name}` | [`DataStreamDef`] |
//! | `ism_policy/{id}` | [`LifecyclePolicy`] (`kind = ism`) |
//! | `ilm_policy/{name}` | [`LifecyclePolicy`] (`kind = ilm`) |
//! | `managed/{index}` | [`ManagedIndex`] |
//! | `ilm/status` | `{"operation_mode": "RUNNING"}` |
//!
//! The executor runs only when the caller supplies the leader identity that
//! matches [`crate::index::IndexEngine::node_id`]; `crates/search` never depends
//! on `crates/controlplane`.

pub mod datastream;
pub mod executor;
pub mod hidden;
pub mod ilm;
pub mod ism;
pub mod rollover;
pub mod validate;

use std::collections::BTreeMap;

use serde_json::{json, Value};
use uuid::Uuid;

use crate::error::SearchError;

use crate::index::IndexEngine;

/// The reserved metadata container that carries lifecycle definitions.
pub const LIFECYCLE_CONTAINER: &str = ".os-lifecycle";
/// Row-key prefixes inside the metadata container.
pub const DATA_STREAM_PREFIX: &str = "data_stream/";
pub const ISM_POLICY_PREFIX: &str = "ism_policy/";
pub const ILM_POLICY_PREFIX: &str = "ilm_policy/";
pub const MANAGED_PREFIX: &str = "managed/";
pub const ILM_STATUS_ROW: &str = "ilm/status";
/// The two `_ilm/start` / `_ilm/stop` operation modes.
pub const ILM_MODE_RUNNING: &str = "RUNNING";
pub const ILM_MODE_STOPPED: &str = "STOPPED";

/// Whether a policy is an OpenSearch ISM policy or an Elasticsearch ILM policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyKind {
    Ism,
    Ilm,
}

impl PolicyKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ism => "ism",
            Self::Ilm => "ilm",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "ism" => Some(Self::Ism),
            "ilm" => Some(Self::Ilm),
            _ => None,
        }
    }
}

/// One durable data-stream definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataStreamDef {
    pub name: String,
    pub generation: u32,
    /// Backing indices in generation order; the last one is the write index.
    pub indices: Vec<String>,
    /// The index template that created the first backing index.
    pub template: String,
}

impl DataStreamDef {
    pub fn write_index(&self) -> Option<&str> {
        self.indices.last().map(String::as_str)
    }

    pub fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "generation": self.generation,
            "indices": self.indices,
            "template": self.template,
        })
    }

    pub fn from_json(value: &Value) -> Result<Self, SearchError> {
        let name = required_str(value, "name")?;
        let generation = value
            .get("generation")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n > 0)
            .ok_or_else(|| corrupt("data stream", "generation is not a positive integer"))?;
        let indices = value
            .get("indices")
            .and_then(Value::as_array)
            .ok_or_else(|| corrupt("data stream", "indices is not an array"))?
            .iter()
            .map(|entry| {
                entry
                    .as_str()
                    .map(str::to_string)
                    .ok_or_else(|| corrupt("data stream", "an indices entry is not a string"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        if indices.is_empty() {
            return Err(corrupt(
                "data stream",
                "a data stream must have at least one backing index",
            ));
        }
        let template = value
            .get("template")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        Ok(Self {
            name,
            generation,
            indices,
            template,
        })
    }
}

/// A lifecycle action this build implements (FR-OS-1005…1008).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionName {
    Rollover,
    ReadOnly,
    ReadWrite,
    ForceMerge,
    ReplicaCount,
    Delete,
    Snapshot,
}

impl ActionName {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rollover => "rollover",
            Self::ReadOnly => "read_only",
            Self::ReadWrite => "read_write",
            Self::ForceMerge => "force_merge",
            Self::ReplicaCount => "replica_count",
            Self::Delete => "delete",
            Self::Snapshot => "snapshot",
        }
    }
}

/// One validated action inside a policy state/phase.
#[derive(Debug, Clone, PartialEq)]
pub struct PolicyAction {
    pub name: ActionName,
    /// The action's own body (`{"max_docs": 1}` for rollover, `{}` otherwise).
    pub body: Value,
}

/// One state/phase transition with its real conditions.
#[derive(Debug, Clone, PartialEq)]
pub struct PolicyTransition {
    pub state: String,
    pub conditions: Value,
}

/// One state (ISM) or phase (ILM).
#[derive(Debug, Clone, PartialEq)]
pub struct PolicyState {
    pub name: String,
    pub actions: Vec<PolicyAction>,
    pub transitions: Vec<PolicyTransition>,
}

/// A normalized ISM or ILM policy.
#[derive(Debug, Clone, PartialEq)]
pub struct LifecyclePolicy {
    pub kind: PolicyKind,
    pub id: String,
    pub states: Vec<PolicyState>,
}

impl LifecyclePolicy {
    pub fn first_state(&self) -> Option<&PolicyState> {
        self.states.first()
    }

    pub fn state(&self, name: &str) -> Option<&PolicyState> {
        self.states.iter().find(|state| state.name == name)
    }

    pub fn to_json(&self) -> Value {
        let states: Vec<Value> = self
            .states
            .iter()
            .map(|state| {
                let actions: Vec<Value> = state
                    .actions
                    .iter()
                    .map(|action| {
                        json!({ "name": action.name.as_str(), "body": action.body })
                    })
                    .collect();
                let transitions: Vec<Value> = state
                    .transitions
                    .iter()
                    .map(|transition| {
                        json!({
                            "state": transition.state,
                            "conditions": transition.conditions,
                        })
                    })
                    .collect();
                json!({
                    "name": state.name,
                    "actions": actions,
                    "transitions": transitions,
                })
            })
            .collect();
        json!({
            "kind": self.kind.as_str(),
            "id": self.id,
            "states": states,
        })
    }

    pub fn from_json(value: &Value) -> Result<Self, SearchError> {
        let kind = value
            .get("kind")
            .and_then(Value::as_str)
            .and_then(PolicyKind::parse)
            .ok_or_else(|| corrupt("policy", "kind is not ism|ilm"))?;
        let id = required_str(value, "id")?;
        let states = value
            .get("states")
            .and_then(Value::as_array)
            .ok_or_else(|| corrupt("policy", "states is not an array"))?
            .iter()
            .map(|state| {
                let name = required_str(state, "name")?;
                let actions = state
                    .get("actions")
                    .and_then(Value::as_array)
                    .ok_or_else(|| corrupt("policy", "actions is not an array"))?
                    .iter()
                    .map(|action| {
                        let raw = action
                            .get("name")
                            .and_then(Value::as_str)
                            .ok_or_else(|| corrupt("policy", "an action has no name"))?;
                        let name = validate::action_name(raw)?;
                        Ok(PolicyAction {
                            name,
                            body: action.get("body").cloned().unwrap_or(Value::Null),
                        })
                    })
                    .collect::<Result<Vec<_>, SearchError>>()?;
                let transitions = state
                    .get("transitions")
                    .and_then(Value::as_array)
                    .map(|list| {
                        list.iter()
                            .map(|transition| {
                                Ok(PolicyTransition {
                                    state: required_str(transition, "state")?,
                                    conditions: transition
                                        .get("conditions")
                                        .cloned()
                                        .unwrap_or(Value::Null),
                                })
                            })
                            .collect::<Result<Vec<_>, SearchError>>()
                    })
                    .transpose()?
                    .unwrap_or_default();
                Ok(PolicyState {
                    name,
                    actions,
                    transitions,
                })
            })
            .collect::<Result<Vec<_>, SearchError>>()?;
        Ok(Self { kind, id, states })
    }
}

/// Whether a recorded action has finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppliedStatus {
    /// Written before the action runs; a restart reconciles it.
    Applying,
    /// The action completed (or was proven already applied).
    Applied,
}

impl AppliedStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Applying => "applying",
            Self::Applied => "applied",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "applying" => Some(Self::Applying),
            "applied" => Some(Self::Applied),
            _ => None,
        }
    }
}

/// The durable record of one attempted action.
#[derive(Debug, Clone, PartialEq)]
pub struct AppliedAction {
    pub state: String,
    pub action: String,
    pub status: AppliedStatus,
    pub started_at: u64,
    /// The data-stream generation observed before a rollover.
    pub generation: u32,
    pub outcome: Option<String>,
}

impl AppliedAction {
    fn to_json(&self) -> Value {
        json!({
            "state": self.state,
            "action": self.action,
            "status": self.status.as_str(),
            "started_at": self.started_at,
            "generation": self.generation,
            "outcome": self.outcome,
        })
    }

    fn from_json(value: &Value) -> Result<Self, SearchError> {
        Ok(Self {
            state: required_str(value, "state")?,
            action: required_str(value, "action")?,
            status: value
                .get("status")
                .and_then(Value::as_str)
                .and_then(AppliedStatus::parse)
                .ok_or_else(|| corrupt("managed", "status is not applying|applied"))?,
            started_at: value
                .get("started_at")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            generation: value
                .get("generation")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(0),
            outcome: value
                .get("outcome")
                .and_then(Value::as_str)
                .map(str::to_string),
        })
    }
}

/// One index (or data-stream write index) attached to a policy.
#[derive(Debug, Clone, PartialEq)]
pub struct ManagedIndex {
    pub index: String,
    pub kind: PolicyKind,
    pub policy_id: String,
    /// The current ISM state or ILM phase.
    pub state: String,
    pub applied: Vec<AppliedAction>,
}

impl ManagedIndex {
    pub fn applied(&self, state: &str, action: &str) -> Option<&AppliedAction> {
        self.applied
            .iter()
            .find(|record| record.state == state && record.action == action)
    }

    pub fn to_json(&self) -> Value {
        json!({
            "index": self.index,
            "kind": self.kind.as_str(),
            "policy_id": self.policy_id,
            "state": self.state,
            "applied": self.applied.iter().map(AppliedAction::to_json).collect::<Vec<_>>(),
        })
    }

    pub fn from_json(value: &Value) -> Result<Self, SearchError> {
        Ok(Self {
            index: required_str(value, "index")?,
            kind: value
                .get("kind")
                .and_then(Value::as_str)
                .and_then(PolicyKind::parse)
                .ok_or_else(|| corrupt("managed", "kind is not ism|ilm"))?,
            policy_id: required_str(value, "policy_id")?,
            state: required_str(value, "state")?,
            applied: value
                .get("applied")
                .and_then(Value::as_array)
                .map(|list| {
                    list.iter()
                        .map(AppliedAction::from_json)
                        .collect::<Result<Vec<_>, SearchError>>()
                })
                .transpose()?
                .unwrap_or_default(),
        })
    }
}

/// Everything decoded from `.os-lifecycle`.
#[derive(Debug, Default)]
pub struct LifecycleState {
    pub data_streams: BTreeMap<String, DataStreamDef>,
    pub ism_policies: BTreeMap<String, LifecyclePolicy>,
    pub ilm_policies: BTreeMap<String, LifecyclePolicy>,
    pub managed: BTreeMap<String, ManagedIndex>,
    pub operation_mode: String,
}

fn corrupt(section: &str, detail: &str) -> SearchError {
    SearchError::CorruptSegment {
        section: section.into(),
        detail: detail.into(),
    }
}

fn required_str(value: &Value, key: &str) -> Result<String, SearchError> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| corrupt("lifecycle", &format!("row has no [{key}]")))
}

impl IndexEngine {
    fn lifecycle_container_id(&self) -> Result<Uuid, SearchError> {
        if let Ok(container) = self
            .catalog
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .describe(&self.namespace, LIFECYCLE_CONTAINER)
        {
            return Ok(container.id);
        }
        let mut catalog = self
            .catalog
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        match catalog.create_from_definition(
            &self.namespace,
            LIFECYCLE_CONTAINER,
            &crate::index::definition(),
        ) {
            Ok(id) => Ok(id),
            Err(spacestorage_types::TypeError::AlreadyExists) => catalog
                .describe(&self.namespace, LIFECYCLE_CONTAINER)
                .map(|container| container.id)
                .map_err(|error| SearchError::IllegalArgument {
                    reason: format!("lifecycle container [{LIFECYCLE_CONTAINER}] is unavailable: {error}"),
                }),
            Err(error) => Err(SearchError::IllegalArgument {
                reason: format!(
                    "catalog refused lifecycle container [{LIFECYCLE_CONTAINER}]: {error}"
                ),
            }),
        }
    }

    pub(crate) fn put_lifecycle_row(&self, key: &str, body: &Value) -> Result<(), SearchError> {
        let container = self.lifecycle_container_id()?;
        let bytes = serde_json::to_vec(body).map_err(|error| SearchError::CorruptSegment {
            section: "lifecycle".into(),
            detail: error.to_string(),
        })?;
        crate::catalog_projection::put_row(
            &mut self
                .catalog
                .write()
                .unwrap_or_else(|poison| poison.into_inner()),
            container,
            key,
            bytes,
        )
        .map_err(crate::index::map_type_error)
    }

    fn lifecycle_rows(&self, prefix: &str) -> Result<Vec<(String, Value)>, SearchError> {
        let container = match self
            .catalog
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .describe(&self.namespace, LIFECYCLE_CONTAINER)
        {
            Ok(container) => container.id,
            Err(spacestorage_types::TypeError::NotFound) => return Ok(Vec::new()),
            Err(error) => {
                return Err(SearchError::IllegalArgument {
                    reason: format!("lifecycle container lookup failed: {error}"),
                })
            }
        };
        let rows: Vec<(String, Vec<u8>)> = {
            let catalog = self
                .catalog
                .read()
                .unwrap_or_else(|poison| poison.into_inner());
            let mut rows = Vec::new();
            for key in catalog.keys(container).map_err(crate::index::map_type_error)? {
                if let Some(name) = key.strip_prefix(prefix) {
                    if let Some(bytes) = catalog
                        .get(container, &key)
                        .map_err(crate::index::map_type_error)?
                    {
                        rows.push((name.to_string(), bytes.to_vec()));
                    }
                }
            }
            rows
        };
        rows.into_iter()
            .map(|(name, bytes)| {
                serde_json::from_slice(&bytes)
                    .map(|body| (name, body))
                    .map_err(|error| SearchError::CorruptSegment {
                        section: "lifecycle".into(),
                        detail: error.to_string(),
                    })
            })
            .collect()
    }

    pub(crate) fn delete_lifecycle_row(&self, key: &str) -> Result<bool, SearchError> {
        let container = self.lifecycle_container_id()?;
        crate::catalog_projection::delete_row(
            &mut self
                .catalog
                .write()
                .unwrap_or_else(|poison| poison.into_inner()),
            container,
            key,
        )
        .map_err(crate::index::map_type_error)
    }

    /// One lifecycle row by exact key, decoded.
    fn lifecycle_row(&self, key: &str) -> Result<Option<Value>, SearchError> {
        let container = match self
            .catalog
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .describe(&self.namespace, LIFECYCLE_CONTAINER)
        {
            Ok(container) => container.id,
            Err(spacestorage_types::TypeError::NotFound) => return Ok(None),
            Err(error) => {
                return Err(SearchError::IllegalArgument {
                    reason: format!("lifecycle container lookup failed: {error}"),
                })
            }
        };
        let bytes = {
            let catalog = self
                .catalog
                .read()
                .unwrap_or_else(|poison| poison.into_inner());
            catalog
                .get(container, key)
                .map_err(crate::index::map_type_error)?
                .map(|bytes| bytes.to_vec())
        };
        bytes
            .map(|bytes| {
                serde_json::from_slice(&bytes).map_err(|error| SearchError::CorruptSegment {
                    section: "lifecycle".into(),
                    detail: error.to_string(),
                })
            })
            .transpose()
    }

    /// Load every lifecycle row into [`LifecycleState`]. Called by
    /// `load_from_catalog` before any index is opened, so a policy attached
    /// before a restart still resumes after it.
    pub(crate) fn load_lifecycle(&self) -> Result<(), SearchError> {
        let mut state = LifecycleState {
            operation_mode: ILM_MODE_RUNNING.to_string(),
            ..LifecycleState::default()
        };
        for (name, body) in self.lifecycle_rows(DATA_STREAM_PREFIX)? {
            state
                .data_streams
                .insert(name, DataStreamDef::from_json(&body)?);
        }
        for (id, body) in self.lifecycle_rows(ISM_POLICY_PREFIX)? {
            state.ism_policies.insert(id, LifecyclePolicy::from_json(&body)?);
        }
        for (id, body) in self.lifecycle_rows(ILM_POLICY_PREFIX)? {
            state.ilm_policies.insert(id, LifecyclePolicy::from_json(&body)?);
        }
        for (index, body) in self.lifecycle_rows(MANAGED_PREFIX)? {
            state.managed.insert(index, ManagedIndex::from_json(&body)?);
        }
        // `_ilm/stop` is a durable row: a restart resumes the mode it recorded.
        if let Some(body) = self.lifecycle_row(ILM_STATUS_ROW)? {
            if let Some(mode) = body.get("operation_mode").and_then(Value::as_str) {
                if mode == ILM_MODE_RUNNING || mode == ILM_MODE_STOPPED {
                    state.operation_mode = mode.to_string();
                }
            }
        }
        *self.lifecycle.write() = state;
        Ok(())
    }

    pub(crate) fn save_data_stream(&self, def: &DataStreamDef) -> Result<(), SearchError> {
        self.put_lifecycle_row(&format!("{DATA_STREAM_PREFIX}{}", def.name), &def.to_json())?;
        self.lifecycle
            .write()
            .data_streams
            .insert(def.name.clone(), def.clone());
        Ok(())
    }

    pub(crate) fn save_policy(&self, policy: &LifecyclePolicy) -> Result<(), SearchError> {
        let prefix = match policy.kind {
            PolicyKind::Ism => ISM_POLICY_PREFIX,
            PolicyKind::Ilm => ILM_POLICY_PREFIX,
        };
        self.put_lifecycle_row(&format!("{prefix}{}", policy.id), &policy.to_json())?;
        let mut state = self.lifecycle.write();
        match policy.kind {
            PolicyKind::Ism => state.ism_policies.insert(policy.id.clone(), policy.clone()),
            PolicyKind::Ilm => state.ilm_policies.insert(policy.id.clone(), policy.clone()),
        };
        Ok(())
    }

    pub(crate) fn save_managed(&self, managed: &ManagedIndex) -> Result<(), SearchError> {
        self.put_lifecycle_row(
            &format!("{MANAGED_PREFIX}{}", managed.index),
            &managed.to_json(),
        )?;
        self.lifecycle
            .write()
            .managed
            .insert(managed.index.clone(), managed.clone());
        Ok(())
    }

    pub(crate) fn delete_managed_row(&self, index: &str) -> Result<(), SearchError> {
        self.delete_lifecycle_row(&format!("{MANAGED_PREFIX}{index}"))?;
        self.lifecycle.write().managed.remove(index);
        Ok(())
    }

    /// The decoded policy for one managed index.
    pub(crate) fn managed_policy(&self, managed: &ManagedIndex) -> Option<LifecyclePolicy> {
        let state = self.lifecycle.read();
        match managed.kind {
            PolicyKind::Ism => state.ism_policies.get(&managed.policy_id).cloned(),
            PolicyKind::Ilm => state.ilm_policies.get(&managed.policy_id).cloned(),
        }
    }

    pub fn data_stream(&self, name: &str) -> Option<DataStreamDef> {
        self.lifecycle.read().data_streams.get(name).cloned()
    }

    pub fn data_streams(&self) -> Vec<DataStreamDef> {
        self.lifecycle
            .read()
            .data_streams
            .values()
            .cloned()
            .collect()
    }

    pub fn ism_policy(&self, id: &str) -> Option<LifecyclePolicy> {
        self.lifecycle.read().ism_policies.get(id).cloned()
    }

    pub fn ilm_policy(&self, id: &str) -> Option<LifecyclePolicy> {
        self.lifecycle.read().ilm_policies.get(id).cloned()
    }

    pub fn managed_index(&self, index: &str) -> Option<ManagedIndex> {
        self.lifecycle.read().managed.get(index).cloned()
    }
}
