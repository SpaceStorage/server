//! ISM policy CRUD, attach/remove and `_plugins/_ism/explain` (`T156`;
//! FR-OS-1005, 1006).
//!
//! The policy is a real state machine: `states[]` with ordered `actions` and
//! `transitions` that name another state. `_plugins/_ism/explain` reports the
//! actual current state from the durable `managed/{index}` row, never a
//! fabricated one.

use serde_json::{json, Map, Value};

use crate::error::SearchError;
use crate::index::IndexEngine;

use super::validate::{parse_action, validate_policy};
use super::{LifecyclePolicy, ManagedIndex, PolicyKind, PolicyState, PolicyTransition};

/// Parse an ISM policy body into the normalized policy.
pub fn parse_ism_policy(id: &str, body: &Value) -> Result<LifecyclePolicy, SearchError> {
    let policy = body.get("policy").unwrap_or(body);
    let states = policy
        .get("states")
        .and_then(Value::as_array)
        .ok_or_else(|| SearchError::IllegalArgument {
            reason: "[policy.states] must be an array".into(),
        })?;
    if states.is_empty() {
        return Err(SearchError::IllegalArgument {
            reason: "[policy.states] must not be empty".into(),
        });
    }
    let states: Vec<PolicyState> = states
        .iter()
        .map(|state| {
            let name = state
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| SearchError::IllegalArgument {
                    reason: "every ISM state needs a [name]".into(),
                })?
                .to_string();
            let actions = parse_actions(state, &name)?;
            let transitions = state
                .get("transitions")
                .and_then(Value::as_array)
                .map(|list| {
                    list.iter()
                        .map(|transition| {
                            let target = transition
                                .get("state_name")
                                .or_else(|| transition.get("state"))
                                .and_then(Value::as_str)
                                .ok_or_else(|| SearchError::IllegalArgument {
                                    reason: format!(
                                        "state [{name}] has a transition without [state_name]"
                                    ),
                                })?;
                            Ok(PolicyTransition {
                                state: target.to_string(),
                                conditions: transition
                                    .get("conditions")
                                    .cloned()
                                    .unwrap_or_else(|| json!({})),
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
    let policy = LifecyclePolicy {
        kind: PolicyKind::Ism,
        id: id.to_string(),
        states,
    };
    validate_policy(&policy)?;
    Ok(policy)
}

fn parse_actions(state: &Value, name: &str) -> Result<Vec<super::PolicyAction>, SearchError> {
    let list = state
        .get("actions")
        .and_then(Value::as_array)
        .ok_or_else(|| SearchError::IllegalArgument {
            reason: format!("ISM state [{name}] needs an [actions] array"),
        })?;
    list.iter()
        .map(|action| parse_action(action, &format!("ISM state [{name}]")))
        .collect()
}

fn policy_document(policy: &LifecyclePolicy) -> Value {
    let states: Vec<Value> = policy
        .states
        .iter()
        .map(|state| {
            let mut actions = Vec::new();
            for action in &state.actions {
                let mut one = Map::new();
                one.insert(action.name.as_str().to_string(), action.body.clone());
                actions.push(Value::Object(one));
            }
            let transitions: Vec<Value> = state
                .transitions
                .iter()
                .map(|transition| {
                    json!({ "state_name": transition.state, "conditions": transition.conditions })
                })
                .collect();
            json!({
                "name": state.name,
                "actions": actions,
                "transitions": transitions,
            })
        })
        .collect();
    json!({ "states": states })
}

impl IndexEngine {
    /// `PUT|POST /_plugins/_ism/policies/{id}`.
    pub fn put_ism_policy(&self, id: &str, body: &Value) -> Result<Value, SearchError> {
        let policy = parse_ism_policy(id, body)?;
        self.save_policy(&policy)?;
        Ok(json!({
            "_id": id,
            "_version": 1,
            "_seq_no": 0,
            "_primary_term": 1,
            "policy": policy_document(&policy),
        }))
    }

    /// `GET /_plugins/_ism/policies[/{id}]`.
    pub fn ism_policies_json(&self, id: Option<&str>) -> Result<Value, SearchError> {
        let policies = match id {
            Some(id) => vec![self.ism_policy(id).ok_or_else(|| {
                SearchError::ResourceNotFound {
                    kind: "ISM policy".into(),
                    name: id.to_string(),
                }
            })?],
            None => self.lifecycle.read().ism_policies.values().cloned().collect(),
        };
        let rows: Vec<Value> = policies
            .iter()
            .map(|policy| {
                json!({
                    "_id": policy.id,
                    "_version": 1,
                    "_seq_no": 0,
                    "_primary_term": 1,
                    "policy": policy_document(policy),
                })
            })
            .collect();
        Ok(json!({ "policies": rows, "total_policies": rows.len() }))
    }

    /// `DELETE /_plugins/_ism/policies/{id}`.
    pub fn delete_ism_policy(&self, id: &str) -> Result<Value, SearchError> {
        let policy = self
            .ism_policy(id)
            .ok_or_else(|| SearchError::ResourceNotFound {
                kind: "ISM policy".into(),
                name: id.to_string(),
            })?;
        let attached: Vec<String> = self
            .lifecycle
            .read()
            .managed
            .values()
            .filter(|managed| managed.kind == PolicyKind::Ism && managed.policy_id == policy.id)
            .map(|managed| managed.index.clone())
            .collect();
        if !attached.is_empty() {
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "ISM policy [{}] is attached to [{}]; remove it before deleting the policy",
                    policy.id,
                    attached.join(", ")
                ),
            });
        }
        self.delete_lifecycle_row(&format!("{}{}", super::ISM_POLICY_PREFIX, id))?;
        self.lifecycle.write().ism_policies.remove(id);
        Ok(json!({ "result": "deleted", "_id": id }))
    }

    /// `POST /_plugins/_ism/add/{index}`.
    pub fn attach_ism_policy(&self, index: &str, policy_id: &str) -> Result<Value, SearchError> {
        let policy = self
            .ism_policy(policy_id)
            .ok_or_else(|| SearchError::ResourceNotFound {
                kind: "ISM policy".into(),
                name: policy_id.to_string(),
            })?;
        let (target, is_write) = self.resolve_managed_target(index)?;
        super::validate::ensure_policy_can_manage(&target, is_write, &policy)?;
        let first = policy
            .first_state()
            .map(|state| state.name.clone())
            .ok_or_else(|| SearchError::IllegalArgument {
                reason: format!("ISM policy [{policy_id}] has no state"),
            })?;
        let managed = ManagedIndex {
            index: target.clone(),
            kind: PolicyKind::Ism,
            policy_id: policy_id.to_string(),
            state: first,
            applied: Vec::new(),
        };
        self.save_managed(&managed)?;
        Ok(json!({
            "updated_indices": 1,
            "failures": false,
            "failed_indices": [],
            "_id": policy_id,
            "index": target,
        }))
    }

    /// `POST /_plugins/_ism/remove/{index}`.
    pub fn remove_ism_policy(&self, index: &str) -> Result<Value, SearchError> {
        let target = self.resolve_managed_target(index)?.0;
        if self.managed_index(&target).is_none() {
            return Err(SearchError::ResourceNotFound {
                kind: "managed index".into(),
                name: target,
            });
        }
        self.delete_managed_row(&target)?;
        Ok(json!({
            "updated_indices": 1,
            "failures": false,
            "failed_indices": [],
        }))
    }

    /// `GET /_plugins/_ism/explain[/{index}]`.
    pub fn ism_explain(&self, index: Option<&str>) -> Result<Value, SearchError> {
        let managed: Vec<ManagedIndex> = match index {
            Some(index) => {
                let target = self.resolve_managed_target(index)?.0;
                match self.managed_index(&target) {
                    Some(managed) => vec![managed],
                    None => {
                        return Ok(json!({
                            "index": index,
                            "managed": false,
                        }))
                    }
                }
            }
            None => self
                .lifecycle
                .read()
                .managed
                .values()
                .filter(|managed| managed.kind == PolicyKind::Ism)
                .cloned()
                .collect(),
        };
        let mut rows = Map::new();
        for managed in managed {
            rows.insert(managed.index.clone(), explain_row(self, &managed));
        }
        Ok(Value::Object(rows))
    }

    /// `POST /_plugins/_ism/_retry[/{index}]`.
    ///
    /// A retry discards the durable record of the current state's unfinished
    /// step (an `applying` row is what a failed or blocked step leaves behind)
    /// and then runs that one step again for the named index. The second half
    /// only runs while the operation mode is `RUNNING`: `_ilm/stop` pauses
    /// execution, so a paused cluster keeps the cleared record for the next
    /// `_ilm/start` tick instead of acting behind the operator's back.
    pub async fn retry_ism_step(&self, index: Option<&str>) -> Result<Value, SearchError> {
        let targets: Vec<String> = match index {
            Some(index) => {
                let (target, _) = self.resolve_managed_target(index)?;
                if self.managed_index(&target).is_none() {
                    return Err(SearchError::ResourceNotFound {
                        kind: "managed index".into(),
                        name: target,
                    });
                }
                vec![target]
            }
            None => self
                .lifecycle
                .read()
                .managed
                .values()
                .filter(|managed| managed.kind == PolicyKind::Ism)
                .map(|managed| managed.index.clone())
                .collect(),
        };
        let running = self.lifecycle.read().operation_mode == super::ILM_MODE_RUNNING;
        let mut retried = Vec::new();
        let mut retried_steps = Vec::new();
        let mut failed = Vec::new();
        for target in targets {
            let Some(managed) = self.managed_index(&target) else {
                continue;
            };
            let state = managed.state.clone();
            let mut cleared = managed.clone();
            let before = cleared.applied.len();
            cleared.applied.retain(|record| {
                !(record.state == state && record.status == super::AppliedStatus::Applying)
            });
            if cleared.applied.len() != before {
                self.save_managed(&cleared)?;
            }
            for record in &managed.applied {
                if record.state == state && record.status == super::AppliedStatus::Applying {
                    retried_steps.push(format!("{}:{}", record.state, record.action));
                }
            }
            if running {
                match self.tick_one(&cleared).await {
                    Ok(Some(updated)) => self.save_managed(&updated)?,
                    Ok(None) => {}
                    Err(error) => {
                        failed.push(json!({ "index": target, "reason": error.to_string() }));
                        continue;
                    }
                }
            }
            retried.push(target);
        }
        let explain = self
            .ism_explain(None)
            .map(|body| body.as_object().cloned().unwrap_or_default())
            .unwrap_or_default();
        let states: Vec<Value> = retried
            .iter()
            .filter_map(|index| explain.get(index).cloned())
            .collect();
        Ok(json!({
            "updated_indices": retried.len(),
            "failures": !failed.is_empty(),
            "failed_indices": failed,
            "retried": retried,
            "retried_steps": retried_steps,
            "executed": running,
            "operation_mode": self.lifecycle.read().operation_mode,
            "states": states,
        }))
    }

    /// Resolve the index a policy attaches to. A data-stream name attaches to
    /// the current write index and reports that it is the write index.
    pub(crate) fn resolve_managed_target(
        &self,
        target: &str,
    ) -> Result<(String, bool), SearchError> {
        if self.data_stream(target).is_some() {
            let write = self.data_stream_write_index(target)?;
            return Ok((write, true));
        }
        let handle = self.index(target)?;
        let metadata = handle.metadata();
        Ok((target.to_string(), metadata.write_index))
    }
}

/// The explain body for one managed index.
pub(crate) fn explain_row(engine: &IndexEngine, managed: &ManagedIndex) -> Value {
    let policy = engine.managed_policy(managed);
    let state = policy
        .as_ref()
        .and_then(|policy| policy.state(&managed.state));
    let actions: Vec<String> = state
        .map(|state| {
            state
                .actions
                .iter()
                .map(|action| action.name.as_str().to_string())
                .collect()
        })
        .unwrap_or_default();
    let applied: Vec<String> = managed
        .applied
        .iter()
        .filter(|record| record.status == super::AppliedStatus::Applied)
        .map(|record| format!("{}:{}", record.state, record.action))
        .collect();
    json!({
        "index": managed.index,
        "index_uuid": engine
            .index(&managed.index)
            .map(|handle| handle.metadata().uuid.to_string())
            .unwrap_or_default(),
        "policy_id": managed.policy_id,
        "state": {
            "name": managed.state,
            "actions": actions,
        },
        "action": {
            "name": state.and_then(|state| state.actions.first()).map(|action| action.name.as_str()),
        },
        "step": {
            "name": "starting",
        },
        "applied_actions": applied,
        "managed": true,
    })
}
