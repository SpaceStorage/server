//! ILM policy CRUD, phase parity with ISM and `_ilm/explain` (`T157`;
//! FR-OS-1007, 1008).
//!
//! An ILM policy is normalized to the same [`LifecyclePolicy`] the executor
//! drives: phases become ordered states, and the next phase's `min_age` becomes
//! the transition condition. An action with no native implementation is refused
//! by name at policy-write time (see [`super::validate`]).

use std::collections::BTreeMap;

use serde_json::{json, Map, Value};

use crate::error::SearchError;
use crate::index::IndexEngine;

use super::ism::explain_row;
use super::validate::{parse_action, validate_policy};
use super::{LifecyclePolicy, ManagedIndex, PolicyKind, PolicyState, PolicyTransition};

/// The documented ILM phase order; other names follow sorted.
const PHASE_ORDER: [&str; 5] = ["hot", "warm", "cold", "frozen", "delete"];

/// Parse an ILM policy body into the normalized policy.
pub fn parse_ilm_policy(id: &str, body: &Value) -> Result<LifecyclePolicy, SearchError> {
    let policy = body.get("policy").unwrap_or(body);
    let phases = policy
        .get("phases")
        .and_then(Value::as_object)
        .ok_or_else(|| SearchError::IllegalArgument {
            reason: "[policy.phases] must be an object".into(),
        })?;
    if phases.is_empty() {
        return Err(SearchError::IllegalArgument {
            reason: "[policy.phases] must not be empty".into(),
        });
    }
    let mut ordered: Vec<(&String, &Value)> = phases.iter().collect();
    ordered.sort_by_key(|(name, _)| {
        PHASE_ORDER
            .iter()
            .position(|phase| phase == name)
            .unwrap_or(PHASE_ORDER.len())
    });
    let mut states = Vec::with_capacity(ordered.len());
    for (name, body) in &ordered {
        let actions = parse_phase_actions(body, name)?;
        states.push(PolicyState {
            name: (*name).clone(),
            actions,
            transitions: Vec::new(),
        });
    }
    // Chain phases: phase i transitions to i+1 when the next phase's `min_age`
    // is reached. The last phase has no transition.
    for position in 0..states.len().saturating_sub(1) {
        let next_name = states[position + 1].name.clone();
        let next_body = ordered[position + 1].1;
        let min_age = next_body
            .get("min_age")
            .and_then(Value::as_str)
            .unwrap_or("0ms")
            .to_string();
        states[position].transitions.push(PolicyTransition {
            state: next_name,
            conditions: json!({ "min_age": min_age }),
        });
    }
    let policy = LifecyclePolicy {
        kind: PolicyKind::Ilm,
        id: id.to_string(),
        states,
    };
    validate_policy(&policy)?;
    Ok(policy)
}

fn parse_phase_actions(body: &Value, phase: &str) -> Result<Vec<super::PolicyAction>, SearchError> {
    let actions = body.get("actions").ok_or_else(|| SearchError::IllegalArgument {
        reason: format!("ILM phase [{phase}] needs [actions]"),
    })?;
    match actions {
        Value::Object(map) => map
            .iter()
            .map(|(name, value)| {
                let mut one = Map::new();
                one.insert(name.clone(), value.clone());
                parse_action(&Value::Object(one), &format!("ILM phase [{phase}]"))
            })
            .collect(),
        Value::Array(list) => list
            .iter()
            .map(|action| parse_action(action, &format!("ILM phase [{phase}]")))
            .collect(),
        other => Err(SearchError::IllegalArgument {
            reason: format!("ILM phase [{phase}] actions must be an object or array, got {other}"),
        }),
    }
}

fn policy_document(policy: &LifecyclePolicy) -> Value {
    let mut phases = Map::new();
    for (position, state) in policy.states.iter().enumerate() {
        let mut actions = Map::new();
        for action in &state.actions {
            actions.insert(action.name.as_str().to_string(), action.body.clone());
        }
        let mut phase = Map::new();
        phase.insert("actions".into(), Value::Object(actions));
        if position > 0 {
            // The age that gates entering this phase is the previous state's
            // transition condition (`min_age`), reported on the phase it opens.
            if let Some(age) = policy
                .states
                .get(position - 1)
                .and_then(|previous| previous.transitions.first())
                .and_then(|transition| transition.conditions.get("min_age"))
                .and_then(Value::as_str)
            {
                phase.insert("min_age".into(), Value::String(age.to_string()));
            }
        }
        phases.insert(state.name.clone(), Value::Object(phase));
    }
    json!({ "phases": phases })
}

impl IndexEngine {
    /// `PUT|POST /_ilm/policy/{name}`.
    pub fn put_ilm_policy(&self, name: &str, body: &Value) -> Result<Value, SearchError> {
        let policy = parse_ilm_policy(name, body)?;
        self.save_policy(&policy)?;
        self.ensure_ilm_status()?;
        Ok(json!({ "acknowledged": true }))
    }

    /// `GET /_ilm/policy[/{name}]`.
    pub fn ilm_policies_json(&self, name: Option<&str>) -> Result<Value, SearchError> {
        let policies = match name {
            Some(name) => vec![self.ilm_policy(name).ok_or_else(|| {
                SearchError::ResourceNotFound {
                    kind: "ILM policy".into(),
                    name: name.to_string(),
                }
            })?],
            None => self.lifecycle.read().ilm_policies.values().cloned().collect(),
        };
        let mut rows = Map::new();
        for policy in policies {
            rows.insert(
                policy.id.clone(),
                json!({
                    "version": 1,
                    "modified_date": engine_now(self),
                    "policy": policy_document(&policy),
                }),
            );
        }
        Ok(Value::Object(rows))
    }

    /// `DELETE /_ilm/policy/{name}`.
    pub fn delete_ilm_policy(&self, name: &str) -> Result<Value, SearchError> {
        let policy = self
            .ilm_policy(name)
            .ok_or_else(|| SearchError::ResourceNotFound {
                kind: "ILM policy".into(),
                name: name.to_string(),
            })?;
        let attached: Vec<String> = self
            .lifecycle
            .read()
            .managed
            .values()
            .filter(|managed| managed.kind == PolicyKind::Ilm && managed.policy_id == policy.id)
            .map(|managed| managed.index.clone())
            .collect();
        if !attached.is_empty() {
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "ILM policy [{}] is attached to [{}]; remove it before deleting the policy",
                    policy.id,
                    attached.join(", ")
                ),
            });
        }
        self.delete_lifecycle_row(&format!("{}{}", super::ILM_POLICY_PREFIX, name))?;
        self.lifecycle.write().ilm_policies.remove(name);
        Ok(json!({ "acknowledged": true }))
    }

    /// Attach an ILM policy through `index.lifecycle.name` (or detach when the
    /// value is empty).
    pub(crate) fn attach_ilm_policy(
        &self,
        index: &str,
        policy_id: Option<&str>,
    ) -> Result<(), SearchError> {
        let Some(policy_id) = policy_id.filter(|id| !id.is_empty()) else {
            let target = self.resolve_managed_target(index)?.0;
            if self.managed_index(&target).is_some() {
                self.delete_managed_row(&target)?;
            }
            return Ok(());
        };
        let policy = self
            .ilm_policy(policy_id)
            .ok_or_else(|| SearchError::ResourceNotFound {
                kind: "ILM policy".into(),
                name: policy_id.to_string(),
            })?;
        let (target, is_write) = self.resolve_managed_target(index)?;
        super::validate::ensure_policy_can_manage(&target, is_write, &policy)?;
        let first = policy
            .first_state()
            .map(|state| state.name.clone())
            .ok_or_else(|| SearchError::IllegalArgument {
                reason: format!("ILM policy [{policy_id}] has no phase"),
            })?;
        self.save_managed(&ManagedIndex {
            index: target,
            kind: PolicyKind::Ilm,
            policy_id: policy_id.to_string(),
            state: first,
            applied: Vec::new(),
        })?;
        Ok(())
    }

    /// `GET /_ilm/explain` and `GET /{index}/_ilm/explain`.
    pub fn ilm_explain(&self, index: Option<&str>) -> Result<Value, SearchError> {
        let managed: Vec<ManagedIndex> = match index {
            Some(index) => {
                let target = self.resolve_managed_target(index)?.0;
                match self.managed_index(&target) {
                    Some(managed) => vec![managed],
                    None => return Ok(json!({ "indices": {} })),
                }
            }
            None => self
                .lifecycle
                .read()
                .managed
                .values()
                .filter(|managed| managed.kind == PolicyKind::Ilm)
                .cloned()
                .collect(),
        };
        let mut rows: BTreeMap<String, Value> = BTreeMap::new();
        for managed in managed {
            rows.insert(managed.index.clone(), explain_row(self, &managed));
        }
        Ok(json!({
            "indices": rows,
            "operation_mode": self.lifecycle.read().operation_mode,
        }))
    }

    /// `GET /_ilm/status`.
    pub fn ilm_status(&self) -> Value {
        json!({ "operation_mode": self.lifecycle.read().operation_mode })
    }
}

fn engine_now(engine: &IndexEngine) -> u64 {
    engine.touch_now()
}
