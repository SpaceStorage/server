pub mod auth;
mod replica_ops;

use crate::Node;
use crate::lifecycle::{self, NodeState};
use crate::reload;
use spacestorage_admin_proto::{
    AdminOp, EffectiveConfig, EntrypointStatus, ErrorBody, SettingReport, Status, StopResult,
    ThreadsReport,
};
use spacestorage_config::model::Transport;
use spacestorage_release_profile::ReleaseProfile;
use std::collections::HashSet;
use std::sync::Arc;
use uuid::Uuid;

pub struct AdminService;

impl AdminService {
    pub async fn execute(node: &Arc<Node>, op: AdminOp) -> Result<serde_json::Value, ErrorBody> {
        match op {
            AdminOp::Status => Ok(serde_json::to_value(status(node)).unwrap()),
            AdminOp::Config => Ok(serde_json::to_value(config(node)).unwrap()),
            AdminOp::Threads => Ok(serde_json::to_value(threads(node)).unwrap()),
            AdminOp::Buffers => {
                let buffers = node.buffers.reports();
                let sum: u64 = buffers.iter().map(|b| b.capacity_bytes).sum();
                Ok(serde_json::json!({
                    "buffers": buffers,
                    "sum_capacity_bytes": sum,
                    "memory_available_bytes": null,
                    "exceeds_memory": false
                }))
            }
            AdminOp::Reload => {
                if node.state.get() != NodeState::Ready {
                    return Err(ErrorBody {
                        code: "invalid_state".into(),
                        message: "reload only when ready".into(),
                        details: serde_json::json!({"state": node.state.get().as_str()}),
                    });
                }
                let report = reload::reload(node).await?;
                Ok(serde_json::to_value(report).unwrap())
            }
            AdminOp::Stop { wait: _ } => {
                if node.state.get() == NodeState::Draining {
                    return Err(ErrorBody {
                        code: "invalid_state".into(),
                        message: "already draining".into(),
                        details: serde_json::json!({"state": "draining"}),
                    });
                }
                lifecycle::request_drain(node);
                Ok(serde_json::to_value(StopResult {
                    accepted: true,
                    state: "draining".into(),
                    drain_timeout_secs: node.config.load().drain_timeout.as_secs(),
                })
                .unwrap())
            }
            AdminOp::Controllers => controlplane_controllers(node).await,
            AdminOp::RaftStatus { group } => controlplane_raft_status(node, group).await,
            AdminOp::Leases { namespace } => controlplane_leases(node, namespace).await,
            AdminOp::NamespaceList => tenancy_namespace_list(node).await,
            AdminOp::NamespaceCreate { name } => tenancy_namespace_create(node, name).await,
            AdminOp::NamespaceRename { name, new_name } => {
                tenancy_namespace_rename(node, name, new_name).await
            }
            AdminOp::NamespaceDelete { name, cascade } => {
                tenancy_namespace_delete(node, name, cascade).await
            }
            AdminOp::NamespaceDescribe { name } => tenancy_namespace_describe(node, name).await,
            AdminOp::QuotaReplace { name, quotas } => {
                tenancy_quota_replace(node, name, quotas).await
            }
            AdminOp::RoleList => tenancy_role_list(node).await,
            AdminOp::RoleBindingList { namespace } => tenancy_binding_list(node, namespace).await,
            AdminOp::VoterReplace { group, from, to } => {
                controlplane_voter_op(
                    node,
                    spacestorage_controlplane::membership::MembershipOp::Replace { from, to },
                    &group,
                )
                .await
            }
            AdminOp::VoterGrow { group, add } => {
                if add.len() != 2 {
                    return Err(ErrorBody {
                        code: "invalid_argument".into(),
                        message: "VoterGrow requires exactly two ids".into(),
                        details: serde_json::json!({}),
                    });
                }
                controlplane_voter_op(
                    node,
                    spacestorage_controlplane::membership::MembershipOp::Grow {
                        add: [add[0], add[1]],
                    },
                    &group,
                )
                .await
            }
            AdminOp::VoterShrink { group, remove } => {
                if remove.len() != 2 {
                    return Err(ErrorBody {
                        code: "invalid_argument".into(),
                        message: "VoterShrink requires exactly two ids".into(),
                        details: serde_json::json!({}),
                    });
                }
                controlplane_voter_op(
                    node,
                    spacestorage_controlplane::membership::MembershipOp::Shrink {
                        remove: [remove[0], remove[1]],
                    },
                    &group,
                )
                .await
            }
            AdminOp::SetVoters { voters } => {
                controlplane_voter_op(
                    node,
                    spacestorage_controlplane::membership::MembershipOp::SetVoters { voters },
                    "cluster",
                )
                .await
            }
            AdminOp::AdmitMember {
                node_id,
                node_name,
                internodes_address,
                replication_address,
                quorum_domain,
                labels,
            } => {
                controlplane_admit_member(
                    node,
                    node_id,
                    node_name,
                    internodes_address,
                    replication_address,
                    quorum_domain,
                    labels,
                )
                .await
            }
            AdminOp::JoinTokenMint {
                node_name,
                node_id,
                ttl_secs,
            } => membership_join_token_mint(node, node_name, node_id, ttl_secs).await,
            AdminOp::Membership => membership_roster(node).await,
            AdminOp::AuditList {
                cursor,
                limit,
                namespace,
            } => audit_list(node, cursor, limit, namespace).await,
            AdminOp::VersionLogPage {
                after_line,
                limit,
            } => version_log_page(node, after_line, limit).await,
            AdminOp::PrincipalDelete { id, login } => {
                identity_principal_delete(node, id, login).await
            }
            AdminOp::AccessKeyCreate {
                login,
                namespace,
                grants,
                access_key_id,
                secret,
                session_token,
            } => {
                identity_access_key_create(
                    node,
                    login,
                    namespace,
                    grants,
                    access_key_id,
                    secret,
                    session_token,
                )
                .await
            }
            AdminOp::AccessKeyRotate {
                access_key_id,
                secret,
            } => identity_access_key_rotate(node, access_key_id, secret).await,
            AdminOp::AccessKeyRevoke { access_key_id } => {
                identity_access_key_remove(node, access_key_id, false).await
            }
            AdminOp::AccessKeyDelete { access_key_id } => {
                identity_access_key_remove(node, access_key_id, true).await
            }
            AdminOp::AccessKeyList => identity_access_key_list(node).await,
            AdminOp::Drain { node_id } => membership_drain(node, node_id).await,
            AdminOp::Undrain { node_id } => membership_undrain(node, node_id).await,
            AdminOp::ReplicaSet {
                namespace,
                container,
            } => replica_ops::replica_set(node, namespace, container).await,
            AdminOp::ReplicaDrainStatus {
                namespace,
                container,
            } => replica_ops::replica_drain_status(node, namespace, container).await,
            AdminOp::ReplicaDrain {
                namespace,
                container,
                node_id,
            } => replica_ops::replica_drain(node, namespace, container, node_id).await,
            AdminOp::ReplicaDrainMember { node_id } => {
                replica_ops::replica_drain_member(node, node_id).await
            }
            AdminOp::ReplicaUndrain {
                namespace,
                container,
                node_id,
            } => replica_ops::replica_undrain(node, namespace, container, node_id).await,
            AdminOp::ReplicaSetChange {
                namespace,
                container,
                replicas,
            } => replica_ops::replica_set_change(node, namespace, container, replicas).await,
            AdminOp::ReplicaRebalance {
                namespace,
                container,
                target,
            } => replica_ops::replica_rebalance(node, namespace, container, target).await,
            AdminOp::ReplicaRebalanceCancel {
                namespace,
                container,
            } => replica_ops::replica_rebalance_cancel(node, namespace, container).await,
        }
    }
}

async fn append_cluster_and_sync(
    node: &Node,
    op: spacestorage_controlplane::ClusterOp,
) -> Result<(), ErrorBody> {
    let cp = require_cp(node).await?;
    let index = cp.append_cluster(op).await.map_err(cp_err)?;
    cp.wait_cluster_applied_at_least(index)
        .await
        .map_err(cp_err)?;
    let snapshot = cp.cluster_snapshot();
    let _ = lifecycle::sync_from_cluster(node, &snapshot);
    Ok(())
}

fn identity_error(code: &str, message: impl Into<String>) -> ErrorBody {
    ErrorBody {
        code: code.into(),
        message: message.into(),
        details: serde_json::json!({}),
    }
}

fn namespace_name_for_id(
    cp: &spacestorage_controlplane::ControlPlane,
    id: Uuid,
) -> Option<String> {
    cp.tenancy_namespaces()
        .into_iter()
        .find(|record| record.id == id && !record.deleted)
        .map(|record| record.name)
}

async fn identity_principal_delete(
    node: &Node,
    id: Option<Uuid>,
    login: Option<String>,
) -> Result<serde_json::Value, ErrorBody> {
    let cp = require_cp(node).await?;
    let snapshot = cp.cluster_snapshot();
    let found = snapshot.principals.values().find(|record| {
        id.is_some_and(|wanted| record.id == wanted)
            || login
                .as_deref()
                .is_some_and(|wanted| record.login.as_str() == wanted)
    });
    let Some(record) = found else {
        return Err(identity_error("not_found", "principal not found"));
    };
    let record = record.clone();
    cp.append_cluster(spacestorage_controlplane::ClusterOp::DeletePrincipal {
        id: record.id,
    })
    .await
    .map_err(cp_err)?;
    let snapshot = cp.cluster_snapshot();
    let _ = lifecycle::sync_from_cluster(node, &snapshot);
    Ok(serde_json::json!({
        "deleted": true,
        "id": record.id,
        "login": record.login.as_str(),
    }))
}

fn generated_access_key_id() -> String {
    let raw = Uuid::new_v4().simple().to_string().to_uppercase();
    format!("AKIA{}", &raw[..16])
}

fn generated_access_key_secret() -> String {
    let a = Uuid::new_v4().simple().to_string();
    let b = Uuid::new_v4().simple().to_string();
    format!("{a}{b}")
}

async fn identity_access_key_create(
    node: &Node,
    login: String,
    namespace: Option<String>,
    grants: Option<u16>,
    access_key_id: Option<String>,
    secret: Option<String>,
    session_token: Option<String>,
) -> Result<serde_json::Value, ErrorBody> {
    let cp = require_cp(node).await?;
    let snapshot = cp.cluster_snapshot();
    let Some(principal) = snapshot
        .principals
        .values()
        .find(|record| record.login.as_str() == login)
        .cloned()
    else {
        return Err(identity_error("not_found", "principal not found"));
    };
    if !principal.enabled {
        return Err(identity_error("principal_disabled", "principal is disabled"));
    }
    let explicit_namespace = namespace.as_deref();
    let requested = match explicit_namespace {
        Some("") => None,
        Some(name) => Some(name.to_string()),
        None => principal
            .namespace_binding
            .and_then(|id| namespace_name_for_id(&cp, id)),
    };
    if let Some(ref name) = requested {
        if cp.tenancy_namespace_by_name(name).is_none() {
            return Err(identity_error("namespace_not_found", "namespace not found"));
        }
        if let Some(bound) = principal.namespace_binding {
            if namespace_name_for_id(&cp, bound).as_deref() != Some(name.as_str()) {
                return Err(identity_error(
                    "namespace_binding_mismatch",
                    "access key namespace must match the principal binding",
                ));
            }
        }
    }
    let record = spacestorage_authz::AccessKeyRecord {
        access_key_id: access_key_id
            .filter(|id| !id.is_empty())
            .unwrap_or_else(generated_access_key_id),
        secret: secret
            .filter(|value| !value.is_empty())
            .unwrap_or_else(generated_access_key_secret),
        namespace: requested,
        session_token: session_token.filter(|value| !value.is_empty()),
        grants: spacestorage_authz::Verb::from_bits(
            grants.unwrap_or_else(|| spacestorage_authz::Verb::IMPLICIT_TENANT.bits()),
        ),
        login,
    };
    cp.append_cluster(spacestorage_controlplane::ClusterOp::UpsertAccessKey {
        record: record.clone(),
    })
    .await
    .map_err(cp_err)?;
    let snapshot = cp.cluster_snapshot();
    let _ = lifecycle::sync_from_cluster(node, &snapshot);
    Ok(serde_json::to_value(&record).unwrap())
}

async fn identity_access_key_rotate(
    node: &Node,
    access_key_id: String,
    secret: Option<String>,
) -> Result<serde_json::Value, ErrorBody> {
    let cp = require_cp(node).await?;
    let snapshot = cp.cluster_snapshot();
    let Some(existing) = snapshot.access_keys.get(&access_key_id).cloned() else {
        return Err(identity_error("not_found", "access key not found"));
    };
    let mut record = existing;
    record.secret = secret
        .filter(|value| !value.is_empty())
        .unwrap_or_else(generated_access_key_secret);
    // OpenSearch Bearer authenticates `session_token`. Rotating the access-key
    // secret must also rotate that token so the previous Bearer value dies
    // with the previous secret (`031` FR-008 / FR-009).
    if record.session_token.is_some() {
        record.session_token = Some(generated_access_key_secret());
    }
    cp.append_cluster(spacestorage_controlplane::ClusterOp::UpsertAccessKey {
        record: record.clone(),
    })
    .await
    .map_err(cp_err)?;
    let snapshot = cp.cluster_snapshot();
    let _ = lifecycle::sync_from_cluster(node, &snapshot);
    Ok(serde_json::to_value(&record).unwrap())
}

async fn identity_access_key_remove(
    node: &Node,
    access_key_id: String,
    delete: bool,
) -> Result<serde_json::Value, ErrorBody> {
    let cp = require_cp(node).await?;
    let snapshot = cp.cluster_snapshot();
    if !snapshot.access_keys.contains_key(&access_key_id) {
        return Err(identity_error("not_found", "access key not found"));
    }
    let op = if delete {
        spacestorage_controlplane::ClusterOp::DeleteAccessKey { access_key_id: access_key_id.clone() }
    } else {
        spacestorage_controlplane::ClusterOp::RevokeAccessKey { access_key_id: access_key_id.clone() }
    };
    cp.append_cluster(op).await.map_err(cp_err)?;
    let snapshot = cp.cluster_snapshot();
    let _ = lifecycle::sync_from_cluster(node, &snapshot);
    Ok(serde_json::json!({
        "revoked": !delete,
        "deleted": delete,
        "access_key_id": access_key_id,
    }))
}

async fn identity_access_key_list(node: &Node) -> Result<serde_json::Value, ErrorBody> {
    let cp = require_cp(node).await?;
    let snapshot = cp.cluster_snapshot();
    let keys: Vec<serde_json::Value> = snapshot
        .access_keys
        .values()
        .map(|record| {
            serde_json::json!({
                "access_key_id": record.access_key_id,
                "login": record.login,
                "namespace": record.namespace,
                "grants": record.grants.bits(),
                "has_session_token": record.session_token.is_some(),
            })
        })
        .collect();
    Ok(serde_json::json!({ "access_keys": keys }))
}

async fn version_log_page(
    node: &Node,
    after_line: Option<u64>,
    limit: Option<u32>,
) -> Result<serde_json::Value, ErrorBody> {
    let limit = limit.unwrap_or(50).clamp(1, 100) as usize;
    let cfg = node.config.load();
    let data_dir = cfg
        .storage_data_dir
        .as_ref()
        .map(std::path::PathBuf::from)
        .or_else(|| node.config_path.parent().map(|p| p.join("data")));
    let Some(data_dir) = data_dir else {
        return Err(ErrorBody {
            code: "unavailable".into(),
            message: "storage data directory not configured".into(),
            details: serde_json::json!({}),
        });
    };
    let path = data_dir.join("replication/versions.jsonl");
    let after = after_line.unwrap_or(0);
    let (entries, next) = spacestorage_storage::version_log::VersionLog::read_file_page(
        &path,
        after,
        limit,
    )
    .map_err(|e| ErrorBody {
        code: "version_log_read".into(),
        message: e.to_string(),
        details: serde_json::json!({}),
    })?;
    let entries: Vec<serde_json::Value> = entries
        .iter()
        .map(|e| {
            serde_json::json!({
                "op_id": e.op_id,
                "container_id": e.container_id,
                "key": e.key,
                "value_len": e.value.len(),
                "tombstone": e.tombstone,
                "domain_id": e.domain_id,
                "physical_micros": e.physical_micros,
                "logical": e.logical,
                "node_id": e.node_id,
                "storage_mode": e.storage_mode,
                "placement_generation": e.placement_generation,
                "format_major": e.format_major,
            })
        })
        .collect();
    Ok(serde_json::json!({
        "limit": limit,
        "after_line": after,
        "next_line": next,
        "entries": entries,
    }))
}

async fn audit_list(
    node: &Node,
    cursor: Option<String>,
    limit: Option<u32>,
    namespace: Option<String>,
) -> Result<serde_json::Value, ErrorBody> {
    let limit = limit.unwrap_or(50);
    if !(1..=100).contains(&limit) {
        return Err(ErrorBody {
            code: "limit_exceeded".into(),
            message: "limit must be 1..=100".into(),
            details: serde_json::json!({}),
        });
    }
    if let Some(ref c) = cursor {
        if uuid::Uuid::parse_str(c).is_err() {
            return Err(ErrorBody {
                code: "invalid_cursor".into(),
                message: "unrecognized cursor".into(),
                details: serde_json::json!({}),
            });
        }
    }
    let params = spacestorage_authz::AuditListParams {
        limit: limit as usize,
        cursor,
        namespace,
        namespace_id: None,
        namespace_display: None,
    };
    let (entries, next_cursor) = node.audit.list(params).unwrap_or((Vec::new(), None));
    Ok(serde_json::json!({
        "generated_at": "1970-01-01T00:00:00Z",
        "limit": limit,
        "next_cursor": next_cursor,
        "entries": entries,
    }))
}

async fn membership_drain(node: &Node, node_id: Uuid) -> Result<serde_json::Value, ErrorBody> {
    let m = node.membership.read().await;
    let Some(m) = m.as_ref() else {
        return Err(ErrorBody {
            code: "unavailable".into(),
            message: "membership not configured".into(),
            details: serde_json::json!({}),
        });
    };
    m.operator_drain(node_id).map_err(|e| ErrorBody {
        code: "membership".into(),
        message: e.to_string(),
        details: serde_json::json!({}),
    })?;
    Ok(serde_json::json!({ "node_id": node_id, "status": "draining" }))
}

async fn membership_undrain(node: &Node, node_id: Uuid) -> Result<serde_json::Value, ErrorBody> {
    let m = node.membership.read().await;
    let Some(m) = m.as_ref() else {
        return Err(ErrorBody {
            code: "unavailable".into(),
            message: "membership not configured".into(),
            details: serde_json::json!({}),
        });
    };
    m.operator_undrain(node_id).map_err(|e| ErrorBody {
        code: "membership".into(),
        message: e.to_string(),
        details: serde_json::json!({}),
    })?;
    Ok(serde_json::json!({ "node_id": node_id, "status": "ready" }))
}

async fn tenancy_namespace_list(node: &Node) -> Result<serde_json::Value, ErrorBody> {
    let cp = require_cp(node).await?;
    Ok(serde_json::json!({ "namespaces": cp.tenancy_namespaces() }))
}

async fn tenancy_namespace_create(
    node: &Node,
    name: String,
) -> Result<serde_json::Value, ErrorBody> {
    let cp = require_cp(node).await?;
    cp.append_tenancy(spacestorage_tenancy::TenancyOp::NamespaceCreate { name: name.clone() })
        .await
        .map_err(cp_err)?;
    sync_tenancy_cache(node, &cp);
    serde_json::to_value(
        cp.tenancy_namespace_by_name(&name)
            .expect("applied after commit"),
    )
    .map_err(|error| ErrorBody {
        code: "serialization".into(),
        message: error.to_string(),
        details: serde_json::json!({}),
    })
}

async fn tenancy_namespace_rename(
    node: &Node,
    name: String,
    new_name: String,
) -> Result<serde_json::Value, ErrorBody> {
    let cp = require_cp(node).await?;
    let record = cp
        .tenancy_namespace_by_name(&name)
        .ok_or_else(|| ErrorBody {
            code: "NamespaceNotFound".into(),
            message: format!("NamespaceNotFound{{name={name}}}"),
            details: serde_json::json!({ "name": name }),
        })?;
    cp.append_tenancy(spacestorage_tenancy::TenancyOp::NamespaceRename {
        id: record.id,
        new_name: new_name.clone(),
    })
    .await
    .map_err(cp_err)?;
    sync_tenancy_cache(node, &cp);
    Ok(serde_json::to_value(
        cp.tenancy_namespace_by_name(&new_name)
            .expect("applied after commit"),
    )
    .unwrap())
}

async fn tenancy_namespace_delete(
    node: &Node,
    name: String,
    cascade: bool,
) -> Result<serde_json::Value, ErrorBody> {
    let cp = require_cp(node).await?;
    let record = cp
        .tenancy_namespace_by_name(&name)
        .ok_or_else(|| ErrorBody {
            code: "NamespaceNotFound".into(),
            message: format!("NamespaceNotFound{{name={name}}}"),
            details: serde_json::json!({ "name": name }),
        })?;
    if let Some(message) =
        crate::namespace_catalog::namespace_delete_cascade_required(&name, cascade, &node.catalog)
    {
        let containers =
            crate::namespace_catalog::container_ids_for_namespace(&node.catalog, &name);
        return Err(ErrorBody {
            code: "CascadeRequired".into(),
            message,
            details: serde_json::json!({ "containers": containers }),
        });
    }
    cp.append_tenancy(spacestorage_tenancy::TenancyOp::NamespaceDelete {
        id: record.id,
        cascade,
    })
    .await
    .map_err(cp_err)?;
    sync_tenancy_cache(node, &cp);
    Ok(serde_json::json!({ "ok": true }))
}

async fn tenancy_namespace_describe(
    node: &Node,
    name: String,
) -> Result<serde_json::Value, ErrorBody> {
    let cp = require_cp(node).await?;
    let _ = lifecycle::sync_from_cluster(node, &cp.cluster_snapshot());
    let record = cp
        .tenancy_namespace_by_name(&name)
        .ok_or_else(|| ErrorBody {
            code: "NamespaceNotFound".into(),
            message: format!("NamespaceNotFound{{name={name}}}"),
            details: serde_json::json!({ "name": name }),
        })?;
    let containers: Vec<_> = node
        .catalog
        .read()
        .unwrap()
        .list()
        .filter(|container| container.namespace.as_str() == name)
        .map(|container| {
            serde_json::json!({
                "id": container.id,
                "name": container.name.as_str(),
                "type": container.model.machine_name(),
                "encryption": container.encryption,
            })
        })
        .collect();
    Ok(serde_json::json!({ "namespace": record, "containers": containers }))
}

async fn tenancy_quota_replace(
    node: &Node,
    name: String,
    quotas: Vec<spacestorage_admin_proto::QuotaInput>,
) -> Result<serde_json::Value, ErrorBody> {
    if !cfg!(feature = "tenancy-quotas") {
        return Err(ErrorBody {
            code: "Slice7Required".into(),
            message: "QuotaReplace requires tenancy-quotas (slice 7)".into(),
            details: serde_json::json!({}),
        });
    }
    let cp = require_cp(node).await?;
    let record = cp
        .tenancy_namespace_by_name(&name)
        .ok_or_else(|| ErrorBody {
            code: "NamespaceNotFound".into(),
            message: format!("NamespaceNotFound{{name={name}}}"),
            details: serde_json::json!({}),
        })?;
    let quotas = quotas
        .into_iter()
        .map(|quota| {
            Ok(spacestorage_tenancy::QuotaSpec {
                unit: spacestorage_tenancy::QuotaUnit::parse(&quota.unit).map_err(tenancy_err)?,
                limit: quota.limit,
                datatype: quota.datatype,
            })
        })
        .collect::<Result<Vec<_>, ErrorBody>>()?;
    cp.append_tenancy(spacestorage_tenancy::TenancyOp::QuotaReplace {
        id: record.id,
        quotas,
    })
    .await
    .map_err(cp_err)?;
    sync_tenancy_cache(node, &cp);
    Ok(serde_json::json!({ "ok": true }))
}

async fn tenancy_role_list(node: &Node) -> Result<serde_json::Value, ErrorBody> {
    let cp = require_cp(node).await?;
    let snapshot = cp.cluster_snapshot();
    Ok(serde_json::json!({ "roles": snapshot.tenancy_roles.values().collect::<Vec<_>>() }))
}

async fn tenancy_binding_list(
    node: &Node,
    namespace: Option<String>,
) -> Result<serde_json::Value, ErrorBody> {
    let cp = require_cp(node).await?;
    let snapshot = cp.cluster_snapshot();
    let namespace_id = namespace
        .as_deref()
        .and_then(|name| cp.tenancy_namespace_by_name(name))
        .map(|record| record.id);
    let bindings: Vec<_> = snapshot
        .tenancy_bindings
        .values()
        .filter(|binding| namespace.is_none() || binding.namespace_id == namespace_id)
        .collect();
    Ok(serde_json::json!({ "bindings": bindings }))
}

fn tenancy_err(error: spacestorage_tenancy::TenancyError) -> ErrorBody {
    ErrorBody {
        code: match &error {
            spacestorage_tenancy::TenancyError::QuotaUnitUnknown { .. } => "QuotaUnitUnknown",
            spacestorage_tenancy::TenancyError::QuotaNegative => "QuotaNegative",
            _ => "tenancy_error",
        }
        .into(),
        message: error.to_string(),
        details: serde_json::json!({}),
    }
}

fn sync_tenancy_cache(node: &Node, cp: &spacestorage_controlplane::ControlPlane) {
    node.tenancy
        .registry
        .lock()
        .replace_applied(cp.tenancy_namespaces());
    let snapshot = cp.cluster_snapshot();
    *node.tenancy.roles.lock() = snapshot.tenancy_roles.clone();
}

async fn require_cp(
    node: &Node,
) -> Result<Arc<spacestorage_controlplane::ControlPlane>, ErrorBody> {
    node.controlplane
        .read()
        .await
        .clone()
        .ok_or_else(|| ErrorBody {
            code: "unavailable".into(),
            message: "controlplane not started".into(),
            details: serde_json::json!({}),
        })
}

pub(crate) fn cp_err(e: spacestorage_controlplane::Error) -> ErrorBody {
    let code = match &e {
        spacestorage_controlplane::Error::NotLeader { .. } => "not_leader",
        spacestorage_controlplane::Error::Minority { .. } => "Minority",
        spacestorage_controlplane::Error::Slice7Required { .. } => "Slice7Required",
        _ => "controlplane_error",
    };
    ErrorBody {
        code: code.into(),
        message: e.to_string(),
        details: serde_json::json!({}),
    }
}

async fn controlplane_controllers(node: &Node) -> Result<serde_json::Value, ErrorBody> {
    let cp = require_cp(node).await?;
    let view = cp.controllers_view().await;
    // Metadata reads via read-index when follower.
    if let Ok(g) = cp.cluster_group.try_lock() {
        if let Some(cg) = g.as_ref() {
            let _ = cg.read_index().allow_consistent_read().map_err(cp_err)?;
        }
    }
    Ok(serde_json::json!({
        "cluster_primary": view.cluster_primary,
        "cluster_secondaries": view.cluster_secondaries,
        "term": view.term,
        "commit_index": view.commit_index,
        "namespaces": view.namespaces.iter().map(|n| serde_json::json!({
            "namespace_id": n.namespace_id,
            "name": n.name,
            "primary": n.primary,
        })).collect::<Vec<_>>(),
    }))
}

async fn controlplane_raft_status(
    node: &Node,
    group: Option<String>,
) -> Result<serde_json::Value, ErrorBody> {
    let cp = require_cp(node).await?;
    let gid = match group.as_deref() {
        None | Some("cluster") => spacestorage_controlplane::group::GroupId::Cluster,
        Some(s) => {
            let id = uuid::Uuid::parse_str(s).map_err(|e| ErrorBody {
                code: "invalid_argument".into(),
                message: format!("group: {e}"),
                details: serde_json::json!({}),
            })?;
            spacestorage_controlplane::group::GroupId::Namespace(id)
        }
    };
    let st = cp.raft_status(gid).await.map_err(cp_err)?;
    Ok(serde_json::json!({
        "group": st.group.to_string(),
        "term": st.term,
        "commit_index": st.commit_index,
        "role": st.role,
        "leader": st.leader,
        "voters": st.voters,
        "learners": st.learners,
    }))
}

async fn controlplane_leases(
    node: &Node,
    namespace: uuid::Uuid,
) -> Result<serde_json::Value, ErrorBody> {
    let cp = require_cp(node).await?;
    let leases = cp.leases_view(namespace).map_err(cp_err)?;
    Ok(serde_json::to_value(leases).unwrap_or_else(|_| serde_json::json!([])))
}

async fn controlplane_voter_op(
    node: &Node,
    op: spacestorage_controlplane::membership::MembershipOp,
    _group: &str,
) -> Result<serde_json::Value, ErrorBody> {
    let cp = require_cp(node).await?;
    cp.voter_op(op).await.map_err(cp_err)?;
    Ok(serde_json::json!({"ok": true}))
}

async fn controlplane_admit_member(
    node: &Node,
    node_id: uuid::Uuid,
    node_name: String,
    internodes_address: String,
    replication_address: String,
    quorum_domain: String,
    extra_labels: std::collections::BTreeMap<String, String>,
) -> Result<serde_json::Value, ErrorBody> {
    let cp = require_cp(node).await?;
    let mut labels = extra_labels;
    if !internodes_address.is_empty() {
        labels.insert("internodes_address".into(), internodes_address);
    }
    if !replication_address.is_empty() {
        labels.insert("replication_address".into(), replication_address);
    }
    if !quorum_domain.is_empty() {
        labels.insert("quorum_domain".into(), quorum_domain);
    }
    cp.admit_member_with_labels(node_id, node_name, labels)
        .await
        .map_err(cp_err)?;
    // Push the updated CP roster into the local membership view so replica
    // dials see replication_address without waiting for a seed refresh.
    if let Some(svc) = node.membership.read().await.as_ref() {
        let _ = svc.apply_controlplane_roster(cp.membership_roster());
    }
    Ok(serde_json::json!({"ok": true}))
}

async fn require_membership(
    node: &Node,
) -> Result<std::sync::Arc<spacestorage_membership::MembershipService>, ErrorBody> {
    node.membership
        .read()
        .await
        .clone()
        .ok_or_else(|| ErrorBody {
            code: "membership_unavailable".into(),
            message: "membership not started".into(),
            details: serde_json::json!({}),
        })
}

async fn membership_join_token_mint(
    node: &Node,
    node_name: String,
    node_id: Option<uuid::Uuid>,
    ttl_secs: Option<u64>,
) -> Result<serde_json::Value, ErrorBody> {
    let svc = require_membership(node).await?;
    let ttl = std::time::Duration::from_secs(ttl_secs.unwrap_or(12 * 3600));
    let token = svc
        .mint_join_token(&node_name, node_id, ttl)
        .map_err(|e| ErrorBody {
            code: "join_token_mint_failed".into(),
            message: e.to_string(),
            details: serde_json::json!({}),
        })?;
    Ok(serde_json::json!({
        "token": token.token_id,
        "node_name": token.node_name,
        "expires_at_unix_ms": token.expires_at_unix_ms,
    }))
}

async fn membership_roster(node: &Node) -> Result<serde_json::Value, ErrorBody> {
    let svc = require_membership(node).await?;
    let Some(view) = svc.view_snapshot() else {
        return Err(ErrorBody {
            code: "no_view".into(),
            message: "membership has no view yet".into(),
            details: serde_json::json!({}),
        });
    };
    let cp_voter: std::collections::BTreeMap<uuid::Uuid, bool> =
        if let Some(cp) = node.controlplane.read().await.as_ref() {
            cp.membership_roster()
                .into_iter()
                .map(|m| (m.node_id, m.voter))
                .collect()
        } else {
            std::collections::BTreeMap::new()
        };
    let members: Vec<serde_json::Value> = view
        .members
        .values()
        .map(|m| {
            let voter = cp_voter.get(&m.node_id).copied().unwrap_or(m.voter);
            serde_json::json!({
                "node_id": m.node_id,
                "node_name": m.node_name,
                "status": m.status,
                "voter": voter,
            })
        })
        .collect();
    let pending: Vec<serde_json::Value> = view
        .pending
        .values()
        .map(|p| {
            serde_json::json!({
                "node_id": p.node_id,
                "node_name": p.node_name,
            })
        })
        .collect();
    Ok(serde_json::json!({
        "cluster_uuid": view.cluster_uuid,
        "cluster_name": view.cluster_name,
        "members": members,
        "pending": pending,
        "retired_count": view.retired.len(),
    }))
}

fn entrypoint_statuses(node: &Node) -> Vec<EntrypointStatus> {
    let cfg = node.config.load();
    cfg.entrypoints
        .iter()
        .map(|ep| EntrypointStatus {
            name: ep.name.clone(),
            address: ep.address.clone(),
            port: ep.port,
            handler: ep.handler.clone(),
            transport: match ep.transport {
                Transport::Plaintext => "plaintext",
                Transport::Tls => "encrypted",
                Transport::Undeclared => "undeclared",
            }
            .into(),
            cert_expired: node.effective.cert_expired(&ep.name),
            connections_active: 0,
        })
        .collect()
}

fn status(node: &Node) -> Status {
    Status {
        node_name: node.config.load().node_name.clone(),
        state: node.state.get().as_str().into(),
        uptime_seconds: node.started_at.elapsed().as_secs(),
        version: env!("CARGO_PKG_VERSION").into(),
        threads: ThreadsReport {
            total: node.worker_threads,
            busy: node.stats.busy(),
            source: node.threads_source.clone(),
            available_cores: std::thread::available_parallelism()
                .ok()
                .map(|n| n.get() as u32),
        },
        entrypoints: entrypoint_statuses(node),
        buffers: node.buffers.reports(),
        drain_timed_out: node.stats.drain_timed_out(),
        release_profile: Some(ReleaseProfile::CompleteProduct.as_str().into()),
        handlers: Some(node.handler_names()),
    }
}

fn settings_report(node: &Node) -> Vec<SettingReport> {
    let cfg = node.config.load();
    let pending: HashSet<String> = node.effective.pending_restart().into_iter().collect();
    let mark = |name: &str| -> Option<serde_json::Value> {
        if pending.contains(name) {
            Some(serde_json::Value::Bool(true))
        } else {
            None
        }
    };
    vec![
        SettingReport {
            setting: "runtime.threads".into(),
            value: serde_json::json!(node.worker_threads),
            reload_class: "restart_required".into(),
            pending_restart: mark("runtime.threads"),
        },
        SettingReport {
            setting: "runtime.drain_timeout".into(),
            value: serde_json::json!(cfg.drain_timeout.as_secs()),
            reload_class: "live".into(),
            pending_restart: mark("runtime.drain_timeout"),
        },
        SettingReport {
            setting: "log.level".into(),
            value: serde_json::json!(cfg.log_level),
            reload_class: "live".into(),
            pending_restart: mark("log.level"),
        },
        SettingReport {
            setting: "log.format".into(),
            value: serde_json::json!(cfg.log_format),
            reload_class: "restart_required".into(),
            pending_restart: mark("log.format"),
        },
        SettingReport {
            setting: "admin.token_file".into(),
            value: serde_json::json!(cfg.admin_token_file),
            reload_class: "live".into(),
            pending_restart: mark("admin.token_file"),
        },
        SettingReport {
            setting: "entrypoints".into(),
            value: serde_json::to_value(&cfg.entrypoints).unwrap_or(serde_json::Value::Null),
            reload_class: "restart_required".into(),
            pending_restart: mark("entrypoints"),
        },
        SettingReport {
            setting: "buffers".into(),
            value: serde_json::to_value(&cfg.buffers).unwrap_or(serde_json::Value::Null),
            reload_class: "live".into(),
            pending_restart: mark("buffers"),
        },
    ]
}

fn config(node: &Node) -> EffectiveConfig {
    EffectiveConfig {
        node_name: node.config.load().node_name.clone(),
        threads: node.worker_threads,
        threads_source: node.threads_source.clone(),
        drain_timeout_secs: node.config.load().drain_timeout.as_secs(),
        log_level: node.config.load().log_level.clone(),
        log_format: node.config.load().log_format.clone(),
        handlers: node.handler_names(),
        entrypoints: entrypoint_statuses(node),
        buffers: node.buffers.reports(),
        pending_restart: node.effective.pending_restart(),
        settings: settings_report(node),
        release_profile: Some(ReleaseProfile::CompleteProduct.as_str().into()),
    }
}

fn threads(node: &Node) -> ThreadsReport {
    ThreadsReport {
        total: node.worker_threads,
        busy: node.stats.busy(),
        source: node.threads_source.clone(),
        available_cores: std::thread::available_parallelism()
            .ok()
            .map(|n| n.get() as u32),
    }
}
