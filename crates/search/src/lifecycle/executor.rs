//! The single lifecycle executor (`T158`; FR-OS-1009, 1011; constitution XII).
//!
//! Exactly one process runs a policy: the caller supplies the leader identity
//! it resolved from the control plane, and the tick applies only when that
//! identity equals [`IndexEngine::node_id`]. `crates/search` never links the
//! control plane.
//!
//! At most one action per policy runs per tick. The action is recorded durably
//! as `applying` *before* it runs; a restart reconciles the record (a rollover
//! that already advanced the write index and a delete whose index is already
//! gone are marked applied without repeating the side effect). This is what
//! makes SC-015's zero-duplicate claim true across a restart.

use serde_json::{json, Value};

use crate::error::SearchError;
use crate::index::IndexEngine;

use super::validate::ensure_not_deleting_write_index;
use super::{
    ActionName, AppliedAction, AppliedStatus, LifecyclePolicy, ManagedIndex, PolicyState,
};

/// What one tick did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LifecycleTickReport {
    /// True only when this node is the leader and the pass ran.
    pub leader: bool,
    /// True when `_ilm/stop` paused execution, so no action was evaluated.
    pub paused: bool,
    /// One action or state transition applied in this tick (0 or 1 per policy).
    pub applied: u64,
    pub errors: Vec<String>,
}

impl IndexEngine {
    /// Run one lifecycle pass as `leader`.
    ///
    /// `None` (or a different identity) is a no-op: this node is not the elected
    /// executor, so it never touches a managed index. A `_ilm/stop` mode pauses
    /// every managed index until `_ilm/start` records `RUNNING` again.
    pub async fn run_lifecycle_tick(
        &self,
        leader: Option<&str>,
    ) -> Result<LifecycleTickReport, SearchError> {
        if leader != Some(self.node_id()) {
            return Ok(LifecycleTickReport {
                leader: false,
                paused: false,
                applied: 0,
                errors: Vec::new(),
            });
        }
        if self.lifecycle.read().operation_mode != super::ILM_MODE_RUNNING {
            return Ok(LifecycleTickReport {
                leader: true,
                paused: true,
                applied: 0,
                errors: Vec::new(),
            });
        }
        let keys: Vec<String> = self.lifecycle.read().managed.keys().cloned().collect();
        let mut report = LifecycleTickReport {
            leader: true,
            paused: false,
            applied: 0,
            errors: Vec::new(),
        };
        for key in keys {
            let Some(managed) = self.managed_index(&key) else {
                continue;
            };
            match self.tick_one(&managed).await {
                Ok(Some(updated)) => {
                    self.save_managed(&updated)?;
                    report.applied += 1;
                }
                Ok(None) => {}
                Err(error) => report.errors.push(format!("{key}: {error}")),
            }
        }
        Ok(report)
    }

    /// One policy step. `Some(updated)` means one action or transition landed.
    ///
    /// `pub(crate)` because `_plugins/_ism/_retry` re-runs exactly one step for
    /// one managed index instead of waiting for the next tick.
    pub(crate) async fn tick_one(
        &self,
        managed: &ManagedIndex,
    ) -> Result<Option<ManagedIndex>, SearchError> {
        let Some(policy) = self.managed_policy(managed) else {
            return Err(SearchError::ResourceNotFound {
                kind: "policy".into(),
                name: managed.policy_id.clone(),
            });
        };
        let Some(state) = policy.state(&managed.state).cloned() else {
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "managed index [{}] is in state [{}] which policy [{}] does not declare",
                    managed.index, managed.state, policy.id
                ),
            });
        };

        for action in &state.actions {
            let name = action.name.as_str();
            match managed.applied(&state.name, name) {
                Some(record) if record.status == AppliedStatus::Applied => continue,
                Some(_) | None => {}
            }
            // Write the intent durably before the side effect.
            let mut updated = managed.clone();
            let record = match updated.applied(&state.name, name) {
                Some(existing) => existing.clone(),
                None => {
                    let record = AppliedAction {
                        state: state.name.clone(),
                        action: name.to_string(),
                        status: AppliedStatus::Applying,
                        started_at: self.touch_now(),
                        generation: self.current_generation(&managed.index),
                        outcome: None,
                    };
                    updated.applied.push(record.clone());
                    self.save_managed(&updated)?;
                    record
                }
            };
            let (done, outcome) = self.apply_action(&managed.index, action.name, &action.body, &record).await?;
            if !done {
                // A condition is not met yet: leave the record `applying` so a
                // later tick retries without inventing a second record.
                return Ok(None);
            }
            let mut finished = if updated.index == managed.index {
                updated
            } else {
                managed.clone()
            };
            for entry in finished.applied.iter_mut() {
                if entry.state == record.state && entry.action == record.action {
                    entry.status = AppliedStatus::Applied;
                    entry.outcome = Some(outcome.clone());
                    break;
                }
            }
            if action.name == ActionName::Delete {
                // The index (and therefore the managed row) is gone; deleting a
                // row twice is harmless, but there is nothing left to update.
                let _ = self.delete_managed_row(&managed.index);
                return Ok(Some(finished));
            }
            return Ok(Some(finished));
        }

        // Every action of the state is applied: evaluate the real transitions.
        for transition in &state.transitions {
            if !conditions_met(self, &managed.index, &transition.conditions)? {
                continue;
            }            let marker = format!("transition:{}", transition.state);
            if managed
                .applied(&state.name, &marker)
                .is_some_and(|record| record.status == AppliedStatus::Applied)
            {
                continue;
            }
            let mut updated = managed.clone();
            if updated.applied(&state.name, &marker).is_none() {
                updated.applied.push(AppliedAction {
                    state: state.name.clone(),
                    action: marker,
                    status: AppliedStatus::Applied,
                    started_at: self.touch_now(),
                    generation: self.current_generation(&managed.index),
                    outcome: Some(format!("moved to {}", transition.state)),
                });
            }
            updated.state = transition.state.clone();
            return Ok(Some(updated));
        }
        Ok(None)
    }

    fn current_generation(&self, index: &str) -> u32 {
        self.data_stream_of_index(index)
            .and_then(|stream| self.data_stream(&stream))
            .map(|def| def.generation)
            .unwrap_or(0)
    }

    /// Apply one action. Returns `(landed, outcome)`. `landed = false` means a
    /// rollover condition is not met yet and the record stays `applying`.
    async fn apply_action(
        &self,
        index: &str,
        action: ActionName,
        body: &Value,
        record: &AppliedAction,
    ) -> Result<(bool, String), SearchError> {
        match action {
            ActionName::Rollover => {
                let Some(stream) = self.data_stream_of_index(index) else {
                    return Err(SearchError::IllegalArgument {
                        reason: format!(
                            "index [{index}] is not a data-stream backing index, so [rollover] \
                             has no target"
                        ),
                    });
                };
                // Restart reconciliation: a rollover that already advanced the
                // generation is applied once, never twice.
                if let Some(def) = self.data_stream(&stream) {
                    if def.generation > record.generation {
                        return Ok((
                            true,
                            format!(
                                "already rolled over to generation {}",
                                def.generation
                            ),
                        ));
                    }
                }
                let response = self.rollover(&stream, body, None).await?;
                if response.get("rolled_over").and_then(Value::as_bool) == Some(true) {
                    let new_index = response
                        .get("new_index")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    Ok((true, format!("rolled over to {new_index}")))
                } else {
                    Ok((false, "rollover conditions not met".into()))
                }
            }
            ActionName::ReadOnly | ActionName::ReadWrite => {
                let write = action == ActionName::ReadOnly;
                self.update_settings(index, &json!({ "index": { "blocks": { "write": write } } }))
                    .await?;
                Ok((
                    true,
                    if write {
                        "index marked read-only".to_string()
                    } else {
                        "index marked writable".to_string()
                    },
                ))
            }
            ActionName::ReplicaCount => {
                let count = body
                    .as_u64()
                    .or_else(|| body.get("number_of_replicas").and_then(Value::as_u64))
                    .ok_or_else(|| SearchError::IllegalArgument {
                        reason: "[replica_count] has no non-negative number_of_replicas".into(),
                    })?;
                self.update_settings(
                    index,
                    &json!({ "index": { "number_of_replicas": count } }),
                )
                .await?;
                Ok((true, format!("number_of_replicas set to {count}")))
            }
            ActionName::ForceMerge => {
                self.forcemerge(
                    &[index.to_string()],
                    crate::index::forcemerge::ForceMergeOptions::default(),
                )
                .await?;
                Ok((true, "force merge completed".into()))
            }
            ActionName::Snapshot => {
                let repository = body
                    .get("repository")
                    .and_then(Value::as_str)
                    .ok_or_else(|| SearchError::IllegalArgument {
                        reason: "[snapshot] has no [repository]".into(),
                    })?;
                let name = body
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| SearchError::IllegalArgument {
                        reason: "[snapshot] has no [name]".into(),
                    })?;
                match self
                    .create_snapshot(repository, name, Some(&[index.to_string()]))
                    .await
                {
                    Ok(_) => Ok((true, format!("snapshot {repository}/{name}"))),
                    Err(SearchError::ResourceAlreadyExists { .. }) => {
                        Ok((true, format!("snapshot {repository}/{name} already exists")))
                    }
                    Err(error) => Err(error),
                }
            }
            ActionName::Delete => {
                let is_write = self
                    .index(index)
                    .map(|handle| handle.metadata().write_index)
                    .unwrap_or(false);
                if self.index(index).is_err() {
                    return Ok((true, "index already absent".into()));
                }
                ensure_not_deleting_write_index(index, is_write, action)?;
                self.delete_index(index)?;
                Ok((true, "index deleted".into()))
            }
        }
    }
}

/// Evaluate one transition's real conditions.
fn conditions_met(
    engine: &IndexEngine,
    index: &str,
    conditions: &Value,
) -> Result<bool, SearchError> {
    let Some(object) = conditions.as_object() else {
        return Ok(true);
    };
    if object.is_empty() {
        return Ok(true);
    }
    let stats = engine.index_stats(index).ok();
    for (key, value) in object {
        match key.as_str() {
            "min_age" | "min_index_age" => {
                let text = value.as_str().ok_or_else(|| SearchError::IllegalArgument {
                    reason: format!("[{key}] must be a duration string"),
                })?;
                let threshold = crate::index::parse_duration(text)?;
                let created = engine
                    .index(index)
                    .ok()
                    .map(|handle| creation_millis(&handle.metadata().settings_body))
                    .unwrap_or(0);
                let age =
                    std::time::Duration::from_millis(engine.touch_now().saturating_sub(created));
                if age < threshold {
                    return Ok(false);
                }
            }
            "min_doc_count" | "min_docs" => {
                let threshold = value.as_u64().ok_or_else(|| SearchError::IllegalArgument {
                    reason: format!("[{key}] must be a non-negative integer"),
                })?;
                let live = engine
                    .index(index)
                    .map(|handle| handle.doc_count())
                    .unwrap_or(0);
                if live < threshold {
                    return Ok(false);
                }
            }
            "min_size" => {
                let threshold = bytes(value)?;
                if stats.as_ref().map(|stats| stats.store_bytes).unwrap_or(0) < threshold {
                    return Ok(false);
                }
            }
            other => {
                return Err(SearchError::UnsupportedOperation {
                    clause: other.to_string(),
                    detail: format!(
                        "transition condition [{other}] is not min_age, min_index_age, \
                         min_doc_count or min_size"
                    ),
                })
            }
        }
    }
    Ok(true)
}

fn creation_millis(settings_body: &Value) -> u64 {
    settings_body
        .get("index")
        .and_then(|index| index.get("creation_date"))
        .and_then(|value| {
            value
                .as_u64()
                .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
        })
        .unwrap_or(0)
}

fn bytes(value: &Value) -> Result<u64, SearchError> {
    if let Some(number) = value.as_u64() {
        return Ok(number);
    }
    let text = value.as_str().ok_or_else(|| SearchError::IllegalArgument {
        reason: "[min_size] must be a byte size string".into(),
    })?;
    let split = text
        .find(|ch: char| !ch.is_ascii_digit() && ch != '.')
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let number: f64 = number.parse().map_err(|_| SearchError::IllegalArgument {
        reason: format!("[min_size] value [{text}] is not a byte size"),
    })?;
    let multiplier = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1.0,
        "kb" => 1024.0,
        "mb" => 1024.0 * 1024.0,
        "gb" => 1024.0 * 1024.0 * 1024.0,
        "tb" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        other => {
            return Err(SearchError::IllegalArgument {
                reason: format!("[min_size] unit [{other}] is not b|kb|mb|gb|tb"),
            })
        }
    };
    Ok((number * multiplier) as u64)
}

/// The names of the actions of the current policy state (used by explain/tests).
pub fn pending_actions(policy: &LifecyclePolicy, managed: &ManagedIndex) -> Vec<String> {
    let Some(state): Option<&PolicyState> = policy.state(&managed.state) else {
        return Vec::new();
    };
    state
        .actions
        .iter()
        .filter(|action| {
            managed
                .applied(&state.name, action.name.as_str())
                .is_none_or(|record| record.status != AppliedStatus::Applied)
        })
        .map(|action| action.name.as_str().to_string())
        .collect()
}
