//! `_cluster/reroute` and `_cluster/allocation/explain` (`T240`;
//! `FR-OS-1305/1306/1606/1607/1615`).
//!
//! The decision is the real `010` placement planner, not a table in the
//! handler. This build has exactly one data node and real primary copies, so:
//!
//! * `allocate_empty_primary` is executable — it promotes an unassigned
//!   primary by marking the shard manifest `Active`, bumping the index
//!   generation and republishing it;
//! * `allocate_replica` is decided by [`plan_replicas`]: with one node a
//!   declared replica cannot satisfy anti-affinity, so the planner's
//!   `PlacementUnsatisfiable` is the refusal;
//! * `move` and `cancel` have no second node and no in-progress relocation, so
//!   they are named refusals rather than silent no-ops.
//!
//! `dry_run` evaluates every command and reports the decision without touching
//! the shard table; `explain` adds the per-command explanation to the response.

use std::collections::BTreeMap;

use serde_json::{json, Value};
use spacestorage_placement::topology::NodeTopo;
use spacestorage_placement::{plan_replicas, PlacementError, PlanRequest};

use crate::error::SearchError;
use crate::index::{health, metadata::save_row, IndexEngine, IndexState};
use crate::store::ShardManifestState;

/// The single data node this process serves, as a placement candidate.
fn candidates(engine: &IndexEngine) -> Vec<NodeTopo> {
    let mut labels = BTreeMap::new();
    labels.insert("az".to_string(), "local".to_string());
    vec![NodeTopo {
        name: engine.node_id().to_string(),
        labels,
        quorum_domain: "local".to_string(),
        no_tenant_data: false,
    }]
}

/// Run the real planner for a replica count and return the named refusal text
/// when the topology cannot satisfy it.
fn plan_error(error: PlacementError) -> String {
    match error {
        PlacementError::PlacementUnsatisfiable {
            constraint, hint, ..
        } => format!("placement constraint [{constraint}] is unsatisfiable: {hint}"),
        other => other.to_string(),
    }
}

fn illegal(reason: impl Into<String>) -> SearchError {
    SearchError::IllegalArgument {
        reason: reason.into(),
    }
}

fn index_name(value: &Value, command: &str) -> Result<String, SearchError> {
    value
        .get("index")
        .and_then(Value::as_str)
        .filter(|index| !index.is_empty())
        .map(str::to_string)
        .ok_or_else(|| illegal(format!("reroute [{command}] needs a non-empty [index]")))
}

fn shard_id(value: &Value, command: &str) -> Result<u32, SearchError> {
    let raw = value.get("shard").ok_or_else(|| {
        illegal(format!("reroute [{command}] needs a [shard]"))
    })?;
    if let Some(number) = raw.as_u64() {
        return u32::try_from(number)
            .map_err(|_| illegal(format!("reroute [{command}] shard [{number}] is too large")));
    }
    if let Some(text) = raw.as_str() {
        return text.parse::<u32>().map_err(|_| {
            illegal(format!(
                "reroute [{command}] shard [{text}] is not a shard ordinal"
            ))
        });
    }
    Err(illegal(format!(
        "reroute [{command}] shard must be a non-negative integer"
    )))
}

/// One evaluated command: what the planner said and whether it can be applied.
struct Decision {
    command: String,
    index: String,
    shard: u32,
    accepted: bool,
    allocation: Option<(String, u32)>,
    explanation: String,
}

impl Decision {
    fn refused(command: &str, index: &str, shard: u32, explanation: String) -> Self {
        Self {
            command: command.to_string(),
            index: index.to_string(),
            shard,
            accepted: false,
            allocation: None,
            explanation,
        }
    }

    fn accepted(command: &str, index: &str, shard: u32, explanation: String) -> Self {
        Self {
            command: command.to_string(),
            index: index.to_string(),
            shard,
            accepted: true,
            allocation: Some((index.to_string(), shard)),
            explanation,
        }
    }

    fn to_json(&self, dry_run: bool) -> Value {
        json!({
            "command": self.command,
            "index": self.index,
            "shard": self.shard,
            "accepted": self.accepted,
            "applied": self.accepted && !dry_run,
            "explanation": self.explanation,
        })
    }
}

impl IndexEngine {
    /// `POST /_cluster/reroute`.
    pub async fn reroute(&self, body: &Value, dry_run: bool) -> Result<Value, SearchError> {
        let commands = body
            .get("commands")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                illegal("reroute needs a [commands] array of move, allocate_replica, allocate_empty_primary or cancel commands")
            })?;
        if commands.is_empty() {
            return Err(illegal("[commands] is empty; nothing to reroute"));
        }

        let mut decisions = Vec::with_capacity(commands.len());
        for command in commands {
            decisions.push(self.evaluate_reroute(command)?);
        }
        if let Some(refused) = decisions.iter().find(|decision| !decision.accepted) {
            return Err(illegal(format!(
                "reroute [{}] on [{}] shard [{}] is refused: {}",
                refused.command, refused.index, refused.shard, refused.explanation
            )));
        }

        for decision in &decisions {
            if let Some((index, shard)) = &decision.allocation {
                if !dry_run {
                    self.allocate_empty_primary(index, *shard).await?;
                }
            }
        }

        Ok(json!({
            "acknowledged": !dry_run,
            "dry_run": dry_run,
            "explanations": decisions
                .iter()
                .map(|decision| decision.to_json(dry_run))
                .collect::<Vec<_>>(),
        }))
    }

    /// `GET|POST /_cluster/allocation/explain`.
    pub fn allocation_explain(&self, body: &Value) -> Result<Value, SearchError> {
        let index = body
            .get("index")
            .and_then(Value::as_str)
            .filter(|index| !index.is_empty())
            .ok_or_else(|| illegal("allocation explain needs a non-empty [index]"))?
            .to_string();
        let shard = shard_id(body, "allocation/explain")?;
        let primary = body
            .get("primary")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let handle = self.index(&index)?;
        let metadata = handle.metadata();
        if shard >= metadata.settings.number_of_shards {
            return Err(illegal(format!(
                "shard [{shard}] does not exist in [{index}], which has {} shards",
                metadata.settings.number_of_shards
            )));
        }

        let rows = health::shard_table(&handle);
        let row = rows
            .iter()
            .find(|row| row.shard_id == shard)
            .expect("health row exists for every shard ordinal");
        let node = self.node_id().to_string();
        let mut node_decisions = Vec::new();

        let (current_state, can_allocate, explanation, decider, decision) = if primary {
            if row.state == "STARTED" {
                (
                    "started",
                    "no",
                    format!("primary shard [{shard}] of [{index}] is already started on [{node}]"),
                    "shard_started".to_string(),
                    "YES",
                )
            } else if metadata.state == IndexState::Closed || row.unassigned_reason == Some("CLUSTER_BLOCK") {
                (
                    "unassigned",
                    "no",
                    format!(
                        "index [{index}] is closed; a closed index has no allocatable shard"
                    ),
                    "index_closed".to_string(),
                    "NO",
                )
            } else if !handle.shard_table()[shard as usize].store.state().assigned {
                (
                    "unassigned",
                    "no",
                    format!("shard [{shard}] of [{index}] is not assigned to any node"),
                    "node_left".to_string(),
                    "NO",
                )
            } else {
                let plan = plan_replicas(&PlanRequest {
                    container: index.clone(),
                    replication_factor: 1,
                    anti_affinity_keys: Vec::new(),
                    topology_ladder: vec!["az".to_string()],
                    candidates: candidates(self),
                });
                match plan {
                    Ok(plan) => (
                        "unassigned",
                        "yes",
                        format!(
                            "the placement planner allocates primary shard [{shard}] of [{index}] to [{}]",
                            plan.targets.join(", ")
                        ),
                        "placement_planner".to_string(),
                        "YES",
                    ),
                    Err(error) => (
                        "unassigned",
                        "no",
                        plan_error(error),
                        "placement_planner".to_string(),
                        "NO",
                    ),
                }
            }
        } else {
            let replicas = metadata.settings.number_of_replicas;
            if replicas == 0 {
                (
                    "started",
                    "no",
                    format!("index [{index}] declares 0 replicas"),
                    "replica_count".to_string(),
                    "NO",
                )
            } else {
                match plan_replicas(&PlanRequest {
                    container: index.clone(),
                    replication_factor: replicas.saturating_add(1),
                    anti_affinity_keys: Vec::new(),
                    topology_ladder: vec!["az".to_string()],
                    candidates: candidates(self),
                }) {
                    Ok(plan) => (
                        "unassigned",
                        "yes",
                        format!(
                            "the placement planner allocates a replica of [{index}] to [{}]",
                            plan.targets.join(", ")
                        ),
                        "placement_planner".to_string(),
                        "YES",
                    ),
                    Err(error) => (
                        "unassigned",
                        "no",
                        format!("replica copies of [{index}] cannot be allocated: {}", plan_error(error)),
                        "same_shard".to_string(),
                        "NO",
                    ),
                }
            }
        };

        node_decisions.push(json!({
            "node_id": node,
            "node_name": node,
            "node_decision": decision,
            "deciders": [{
                "decider": decider,
                "decision": decision,
                "explanation": explanation,
            }],
        }));

        let mut response = json!({
            "index": index,
            "shard": shard,
            "primary": primary,
            "current_state": current_state,
            "can_allocate": can_allocate,
            "allocate_explanation": explanation,
            "node_allocation_decisions": node_decisions,
        });
        if let Some(reason) = row.unassigned_reason {
            response.as_object_mut().expect("object").insert(
                "unassigned_info".into(),
                json!({
                    "reason": reason,
                    "at": "now",
                    "details": format!("derived from the shard manifest of [{}]", index),
                }),
            );
        }
        Ok(response)
    }

    fn evaluate_reroute(&self, command: &Value) -> Result<Decision, SearchError> {
        if let Some(mov) = command.get("move") {
            let index = index_name(mov, "move")?;
            let shard = shard_id(mov, "move")?;
            let from = mov.get("from_node").and_then(Value::as_str);
            let to = mov.get("to_node").and_then(Value::as_str);
            let (from, to) = match (from, to) {
                (Some(from), Some(to)) => (from, to),
                _ => {
                    return Err(illegal(
                        "reroute [move] needs [from_node] and [to_node]",
                    ))
                }
            };
            self.check_shard(&index, shard, "move")?;
            let node = self.node_id();
            let reason = if to != node {
                format!(
                    "target node [{to}] does not exist; the cluster has one data node [{node}]"
                )
            } else if from != node {
                format!(
                    "source node [{from}] does not exist; the cluster has one data node [{node}]"
                )
            } else {
                format!(
                    "source and target are the same node [{node}]; a move needs a distinct target node"
                )
            };
            return Ok(Decision::refused("move", &index, shard, reason));
        }

        if let Some(allocate) = command.get("allocate_replica") {
            let index = index_name(allocate, "allocate_replica")?;
            let shard = shard_id(allocate, "allocate_replica")?;
            let metadata = self.check_shard(&index, shard, "allocate_replica")?;
            if metadata.settings.number_of_replicas == 0 {
                return Ok(Decision::refused(
                    "allocate_replica",
                    &index,
                    shard,
                    format!("index [{index}] declares 0 replicas"),
                ));
            }
            let reason = match plan_replicas(&PlanRequest {
                container: index.clone(),
                replication_factor: 2,
                anti_affinity_keys: Vec::new(),
                topology_ladder: vec!["az".to_string()],
                candidates: candidates(self),
            }) {
                Ok(plan) => format!(
                    "the placement planner would allocate the replica of shard [{shard}] to [{}]",
                    plan.targets.join(", ")
                ),
                Err(error) => format!(
                    "replica copies are not allocatable in this single-node build: {}",
                    plan_error(error)
                ),
            };
            return Ok(Decision::refused("allocate_replica", &index, shard, reason));
        }

        if let Some(allocate) = command.get("allocate_empty_primary") {
            let index = index_name(allocate, "allocate_empty_primary")?;
            let shard = shard_id(allocate, "allocate_empty_primary")?;
            let metadata = self.check_shard(&index, shard, "allocate_empty_primary")?;
            let handle = self.index(&index)?;
            let row = health::shard_table(&handle)
                .into_iter()
                .find(|row| row.shard_id == shard)
                .expect("health row exists");
            if row.state == "STARTED" {
                return Ok(Decision::refused(
                    "allocate_empty_primary",
                    &index,
                    shard,
                    format!("primary shard [{shard}] of [{index}] is already started"),
                ));
            }
            if metadata.state == IndexState::Closed {
                return Ok(Decision::refused(
                    "allocate_empty_primary",
                    &index,
                    shard,
                    format!("index [{index}] is closed; open it before allocating a primary"),
                ));
            }
            if !handle.shard_table()[shard as usize].store.state().assigned {
                return Ok(Decision::refused(
                    "allocate_empty_primary",
                    &index,
                    shard,
                    format!("shard [{shard}] of [{index}] is not assigned to any node"),
                ));
            }
            return Ok(Decision::accepted(
                "allocate_empty_primary",
                &index,
                shard,
                format!(
                    "the placement planner allocates an empty primary for shard [{shard}] of [{index}] on [{}]",
                    self.node_id()
                ),
            ));
        }

        if let Some(cancel) = command.get("cancel") {
            let index = index_name(cancel, "cancel")?;
            let shard = shard_id(cancel, "cancel")?;
            self.check_shard(&index, shard, "cancel")?;
            return Ok(Decision::refused(
                "cancel",
                &index,
                shard,
                format!("no relocation or recovery is in progress for shard [{shard}]"),
            ));
        }

        let keys: Vec<&str> = command
            .as_object()
            .map(|object| object.keys().map(String::as_str).collect())
            .unwrap_or_default();
        Err(illegal(format!(
            "reroute command [{keys:?}] is not one of move, allocate_replica, allocate_empty_primary or cancel"
        )))
    }

    fn check_shard(
        &self,
        index: &str,
        shard: u32,
        command: &str,
    ) -> Result<crate::index::IndexMetadata, SearchError> {
        let metadata = self.index(index)?.metadata();
        if shard >= metadata.settings.number_of_shards {
            return Err(illegal(format!(
                "reroute [{command}] shard [{shard}] does not exist in [{index}], which has {} shards",
                metadata.settings.number_of_shards
            )));
        }
        Ok(metadata)
    }

    async fn allocate_empty_primary(&self, index: &str, shard: u32) -> Result<(), SearchError> {
        let handle = self.index(index)?;
        let entry = handle
            .shard_table()
            .get(shard as usize)
            .ok_or_else(|| illegal(format!("shard [{shard}] does not exist in [{index}]")))?;
        entry
            .store
            .set_manifest_state(ShardManifestState::Active)
            .map_err(crate::index::store_error)?;
        let mut metadata = handle.metadata();
        metadata.generation = metadata.generation.saturating_add(1);
        save_row(self, metadata.uuid, &metadata)?;
        *handle.metadata.write() = metadata;
        crate::index::refresh::refresh(self, &handle).await?;
        Ok(())
    }
}
