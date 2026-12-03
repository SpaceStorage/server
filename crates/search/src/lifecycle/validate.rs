//! Policy validation and lifecycle invariants (`T161`; FR-OS-1012, 1004).
//!
//! Two rules are enforced here:
//!
//! * an action with no native implementation is refused by name at policy-write
//!   time (`unsupported_operation` naming `shrink`, `allocate`, …), never silently
//!   dropped at execution time;
//! * a policy that would delete the write index of a data stream is refused
//!   before it is attached (and again before the executor deletes anything).

use std::collections::BTreeSet;

use serde_json::{Map, Value};

use crate::error::SearchError;

use super::{ActionName, LifecyclePolicy, PolicyAction, PolicyState};

/// Resolve one action name, refusing an unimplemented action by name.
pub fn action_name(raw: &str) -> Result<ActionName, SearchError> {
    match raw {
        "rollover" => Ok(ActionName::Rollover),
        "read_only" | "readonly" => Ok(ActionName::ReadOnly),
        "read_write" => Ok(ActionName::ReadWrite),
        "force_merge" | "forcemerge" => Ok(ActionName::ForceMerge),
        "replica_count" | "replicas" => Ok(ActionName::ReplicaCount),
        "delete" => Ok(ActionName::Delete),
        "snapshot" => Ok(ActionName::Snapshot),
        // Documented actions this build has no native implementation for. They
        // are refused by name so a policy cannot claim to do something the
        // executor would silently skip.
        "shrink" | "allocate" | "allocation" | "set_priority" | "freeze"
        | "searchable_snapshot" | "downsample" => Err(SearchError::UnsupportedOperation {
            clause: raw.to_string(),
            detail: format!(
                "lifecycle action [{raw}] has no native implementation in this build; the \
                 supported actions are rollover, read_only, read_write, force_merge, \
                 replica_count, delete and snapshot"
            ),
        }),
        other => Err(SearchError::UnsupportedOperation {
            clause: other.to_string(),
            detail: format!(
                "lifecycle action [{other}] is not a documented action this build implements; \
                 the supported actions are rollover, read_only, read_write, force_merge, \
                 replica_count, delete and snapshot"
            ),
        }),
    }
}

/// Parse one action object such as `{"rollover": {"max_docs": 1}}`.
pub fn parse_action(value: &Value, context: &str) -> Result<PolicyAction, SearchError> {
    let object = value.as_object().ok_or_else(|| SearchError::IllegalArgument {
        reason: format!("{context}: an action must be an object"),
    })?;
    if object.len() != 1 {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "{context}: an action must name exactly one action, got {}",
                object.len()
            ),
        });
    }
    let (raw, body) = object.iter().next().expect("one entry");
    let name = action_name(raw)?;
    validate_action_body(name, body)?;
    Ok(PolicyAction {
        name,
        body: if body.is_null() {
            Value::Object(Map::new())
        } else {
            body.clone()
        },
    })
}

fn validate_action_body(name: ActionName, body: &Value) -> Result<(), SearchError> {
    match name {
        ActionName::Rollover => {
            if !body.is_null() && !body.is_object() {
                return Err(SearchError::IllegalArgument {
                    reason: "[rollover] must be an object of conditions".into(),
                });
            }
            Ok(())
        }
        ActionName::ReplicaCount => {
            let count = match body {
                Value::Number(number) => number.as_u64(),
                Value::Object(map) => map
                    .get("number_of_replicas")
                    .and_then(Value::as_u64),
                _ => None,
            };
            if count.is_none() {
                return Err(SearchError::IllegalArgument {
                    reason: "[replica_count] needs a non-negative [number_of_replicas]".into(),
                });
            }
            Ok(())
        }
        ActionName::Snapshot => {
            let object = body.as_object().ok_or_else(|| SearchError::IllegalArgument {
                reason: "[snapshot] must be an object naming [repository] and [name]".into(),
            })?;
            for key in ["repository", "name"] {
                if !object.get(key).is_some_and(Value::is_string) {
                    return Err(SearchError::IllegalArgument {
                        reason: format!("[snapshot] needs [{key}] as a string"),
                    });
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Validate the whole policy: non-empty states, unique names, real transition
/// targets, and actions resolved by name.
pub fn validate_policy(policy: &LifecyclePolicy) -> Result<(), SearchError> {
    if policy.states.is_empty() {
        return Err(SearchError::IllegalArgument {
            reason: format!("policy [{}] has no states/phases", policy.id),
        });
    }
    let mut names = BTreeSet::new();
    for state in &policy.states {
        if state.name.trim().is_empty() {
            return Err(SearchError::IllegalArgument {
                reason: format!("policy [{}] has an unnamed state/phase", policy.id),
            });
        }
        if !names.insert(state.name.clone()) {
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "policy [{}] declares state/phase [{}] twice",
                    policy.id, state.name
                ),
            });
        }
    }
    for state in &policy.states {
        for transition in &state.transitions {
            if !names.contains(&transition.state) {
                return Err(SearchError::IllegalArgument {
                    reason: format!(
                        "policy [{}] state [{}] transitions to unknown state [{}]",
                        policy.id, state.name, transition.state
                    ),
                });
            }
        }
    }
    Ok(())
}

/// The first action of the first state/phase, when there is one.
pub fn first_action(policy: &LifecyclePolicy) -> Option<&PolicyAction> {
    policy.first_state()?.actions.first()
}

/// Refuse attaching a policy that would delete the write index immediately.
///
/// A data stream's write index is the only index that accepts writes. A policy
/// whose very first action is `delete` would remove it before any rollover
/// created a new one, so it is refused by name at attach time.
pub fn ensure_policy_can_manage(
    index: &str,
    is_write_index: bool,
    policy: &LifecyclePolicy,
) -> Result<(), SearchError> {
    if is_write_index && matches!(first_action(policy).map(|action| action.name), Some(ActionName::Delete))
    {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "policy [{}] starts with [delete] and index [{index}] is the write index of a \
                 data stream; refusing a policy that would delete the write index",
                policy.id
            ),
        });
    }
    Ok(())
}

/// Refuse a delete action aimed at a data-stream write index at execution time.
pub fn ensure_not_deleting_write_index(
    index: &str,
    is_write_index: bool,
    action: ActionName,
) -> Result<(), SearchError> {
    if is_write_index && action == ActionName::Delete {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "refusing to delete [{index}]: it is the write index of a data stream; roll over \
                 first so a newer write index exists"
            ),
        });
    }
    Ok(())
}

/// The action list of the first state, in order (used by unit tests).
pub fn state_actions(policy: &LifecyclePolicy, state: &str) -> Vec<ActionName> {
    policy
        .state(state)
        .map(|state| state.actions.iter().map(|action| action.name).collect())
        .unwrap_or_default()
}

/// A policy state with its actions body, for tests that build one by hand.
pub fn synthetic_state(name: &str, actions: Vec<PolicyAction>) -> PolicyState {
    PolicyState {
        name: name.to_string(),
        actions,
        transitions: Vec::new(),
    }
}
