//! HTTP client for later-not-first surfaces and control-plane CLI ops that were print-only.

use crate::admin_client;
use crate::exit;
use crate::http_client;
use spacestorage_admin_proto::AdminOp;
use std::process::ExitCode;

fn token() -> Option<String> {
    std::env::var("SPACESTORAGE_TOKEN").ok()
}

fn run_json(method: &str, endpoint: &str, path: &str, body: Option<&str>) -> ExitCode {
    match http_client::request(method, endpoint, path, token().as_deref(), body) {
        Ok(r) if r.status == 401 || r.status == 403 => {
            eprintln!("{}", r.body);
            ExitCode::from(exit::UNAUTHORIZED)
        }
        Ok(r) if (200..300).contains(&r.status) => {
            if !r.body.is_empty() {
                println!("{}", r.body);
            }
            ExitCode::from(exit::OK)
        }
        Ok(r) => {
            eprintln!("HTTP {}: {}", r.status, r.body);
            ExitCode::from(exit::CONFIG_INVALID)
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::from(exit::CONNECT)
        }
    }
}

pub fn l0_list(endpoint: &str) -> ExitCode {
    run_json("GET", endpoint, "/v1/l0/containers", None)
}

pub fn l0_create(endpoint: &str, namespace: &str, name: &str, type_name: &str) -> ExitCode {
    let body = serde_json::json!({
        "namespace": namespace,
        "name": name,
        "type_name": type_name,
    });
    run_json(
        "POST",
        endpoint,
        "/v1/l0/containers",
        Some(&body.to_string()),
    )
}

pub fn l0_get(endpoint: &str, namespace: &str, name: &str) -> ExitCode {
    run_json(
        "GET",
        endpoint,
        &format!("/v1/l0/containers/{namespace}/{name}"),
        None,
    )
}

pub fn legal_hold(endpoint: &str, body: &str) -> ExitCode {
    run_json("POST", endpoint, "/v1/legal/holds", Some(body))
}

pub fn legal_erase(endpoint: &str, body: &str) -> ExitCode {
    run_json("POST", endpoint, "/v1/legal/erase", Some(body))
}

pub fn cdc_create(endpoint: &str, body: &str) -> ExitCode {
    run_json("POST", endpoint, "/v1/cdc/streams", Some(body))
}

pub fn composition_create(endpoint: &str, body: &str) -> ExitCode {
    run_json("POST", endpoint, "/v1/compositions", Some(body))
}

pub fn billing_estimate(endpoint: &str, body: &str) -> ExitCode {
    run_json("POST", endpoint, "/v1/billing/estimate", Some(body))
}

pub fn kms_status(endpoint: &str) -> ExitCode {
    run_json("GET", endpoint, "/v1/kms/status", None)
}

pub fn controllers(endpoint: &str) -> ExitCode {
    admin_client::run_admin_op(endpoint, AdminOp::Controllers, Some("json"))
}

pub fn raft_status(endpoint: &str, group: Option<String>) -> ExitCode {
    admin_client::run_admin_op(endpoint, AdminOp::RaftStatus { group }, Some("json"))
}

pub fn set_voters(endpoint: &str, voters: Vec<uuid::Uuid>) -> ExitCode {
    admin_client::run_admin_op(endpoint, AdminOp::SetVoters { voters }, Some("json"))
}

pub fn replica_set(endpoint: &str, namespace: &str, container: &str) -> ExitCode {
    admin_client::run_admin_op(
        endpoint,
        AdminOp::ReplicaSet {
            namespace: namespace.into(),
            container: container.into(),
        },
        Some("json"),
    )
}

pub fn replica_drain_status(endpoint: &str, namespace: &str, container: &str) -> ExitCode {
    admin_client::run_admin_op(
        endpoint,
        AdminOp::ReplicaDrainStatus {
            namespace: namespace.into(),
            container: container.into(),
        },
        Some("json"),
    )
}

pub fn replica_drain(
    endpoint: &str,
    namespace: &str,
    container: &str,
    node_id: uuid::Uuid,
) -> ExitCode {
    admin_client::run_admin_op(
        endpoint,
        AdminOp::ReplicaDrain {
            namespace: namespace.into(),
            container: container.into(),
            node_id,
        },
        Some("json"),
    )
}

pub fn replica_drain_member(endpoint: &str, node_id: uuid::Uuid) -> ExitCode {
    admin_client::run_admin_op(
        endpoint,
        AdminOp::ReplicaDrainMember { node_id },
        Some("json"),
    )
}

pub fn replica_undrain(
    endpoint: &str,
    namespace: &str,
    container: &str,
    node_id: uuid::Uuid,
) -> ExitCode {
    admin_client::run_admin_op(
        endpoint,
        AdminOp::ReplicaUndrain {
            namespace: namespace.into(),
            container: container.into(),
            node_id,
        },
        Some("json"),
    )
}

pub fn replica_set_change(
    endpoint: &str,
    namespace: &str,
    container: &str,
    replicas: Vec<uuid::Uuid>,
) -> ExitCode {
    admin_client::run_admin_op(
        endpoint,
        AdminOp::ReplicaSetChange {
            namespace: namespace.into(),
            container: container.into(),
            replicas,
        },
        Some("json"),
    )
}

pub fn replica_rebalance(
    endpoint: &str,
    namespace: &str,
    container: &str,
    target: Vec<uuid::Uuid>,
) -> ExitCode {
    admin_client::run_admin_op(
        endpoint,
        AdminOp::ReplicaRebalance {
            namespace: namespace.into(),
            container: container.into(),
            target,
        },
        Some("json"),
    )
}

pub fn replica_rebalance_cancel(endpoint: &str, namespace: &str, container: &str) -> ExitCode {
    admin_client::run_admin_op(
        endpoint,
        AdminOp::ReplicaRebalanceCancel {
            namespace: namespace.into(),
            container: container.into(),
        },
        Some("json"),
    )
}

pub fn voter_replace(endpoint: &str, group: String, from: uuid::Uuid, to: uuid::Uuid) -> ExitCode {
    admin_client::run_admin_op(
        endpoint,
        AdminOp::VoterReplace { group, from, to },
        Some("json"),
    )
}

pub fn voter_grow(endpoint: &str, group: String, add: Vec<uuid::Uuid>) -> ExitCode {
    admin_client::run_admin_op(endpoint, AdminOp::VoterGrow { group, add }, Some("json"))
}

pub fn voter_shrink(endpoint: &str, group: String, remove: Vec<uuid::Uuid>) -> ExitCode {
    admin_client::run_admin_op(
        endpoint,
        AdminOp::VoterShrink { group, remove },
        Some("json"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_port_returns_connect() {
        let endpoint = "http://127.0.0.1:1";
        let connect = ExitCode::from(exit::CONNECT);
        assert_eq!(l0_list(endpoint), connect);
        assert_eq!(legal_hold(endpoint, "{}"), connect);
        assert_eq!(legal_erase(endpoint, "{}"), connect);
        assert_eq!(cdc_create(endpoint, "{}"), connect);
        assert_eq!(composition_create(endpoint, "{}"), connect);
        assert_eq!(billing_estimate(endpoint, "{}"), connect);
        assert_eq!(kms_status(endpoint), connect);
        assert_eq!(controllers(endpoint), connect);
        assert_eq!(set_voters(endpoint, vec![uuid::Uuid::nil()]), connect);
        assert_eq!(raft_status(endpoint, Some("cluster".into())), connect);
    }
}
