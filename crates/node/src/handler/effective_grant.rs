//! Load live `EffectiveGrant` for admin-http callers (027).

use crate::Node;
use spacestorage_admin_ui::shell::NavAffordances;
use spacestorage_authz::affordances::{Affordances, affordances_for_grant};
use spacestorage_authz::{
    BindingView, EffectiveGrant, GrantInputs, Session, SessionToken, compute_effective_grant,
};

use super::session_auth::AuthCaller;

pub async fn effective_grant_for_caller(
    node: &Node,
    caller: &AuthCaller,
) -> Option<EffectiveGrant> {
    match caller {
        AuthCaller::AdminToken => Some(EffectiveGrant {
            principal_id: uuid::Uuid::nil(),
            login: "admin".into(),
            cluster_admin: true,
            namespace_id: None,
            namespace_name: None,
            verbs: spacestorage_authz::Verb::ALL.bits(),
            generation: 0,
        }),
        AuthCaller::Session(rec) => load_session_grant(node, rec).await,
    }
}

/// Principal id sentinel for a session minted from the static admin token
/// (`POST /v1/auth/login` with the file token). Static admin sessions have no
/// cluster principal record and are resolved to the synthetic cluster-admin
/// grant below; any other session must resolve a live, enabled, generation-
/// matching principal record (`031` FR-013).
pub const STATIC_ADMIN_PRINCIPAL_ID: uuid::Uuid = uuid::Uuid::nil();

pub fn is_static_admin_session(rec: &SessionToken) -> bool {
    rec.principal_id == STATIC_ADMIN_PRINCIPAL_ID && rec.cluster_admin && rec.login == "admin"
}

pub async fn load_session_grant(node: &Node, rec: &SessionToken) -> Option<EffectiveGrant> {
    if is_static_admin_session(rec) {
        return Some(EffectiveGrant {
            principal_id: uuid::Uuid::nil(),
            login: "admin".into(),
            cluster_admin: true,
            namespace_id: None,
            namespace_name: None,
            verbs: spacestorage_authz::Verb::ALL.bits(),
            generation: rec.generation,
        });
    }
    // Fail closed: a session whose principal record is absent (deleted, not
    // projected on a survivor), disabled, renamed, or past its credential
    // generation is invalid. Missing principal is treated as disabled (FR-013).
    let record = node.principals.get_by_id(rec.principal_id)?;
    if record.login.as_str() != rec.login {
        return None;
    }
    let enabled = record.enabled;
    let current_gen = record.credential_generation;
    let session = Session {
        principal_id: rec.principal_id,
        namespace_id: None,
        credential_generation: rec.generation,
        protocol: "admin-http".into(),
    };
    if session.recheck(enabled, current_gen).is_err() {
        return None;
    }
    let (binding, role_verbs, namespace_name) =
        tenancy_snapshot_for_principal(node, rec.principal_id)
            .await
            .unwrap_or((None, None, None));
    compute_effective_grant(GrantInputs {
        principal_id: rec.principal_id,
        login: rec.login.clone(),
        generation: rec.generation,
        admin_token: false,
        session_cluster_admin: rec.cluster_admin,
        principal_enabled: enabled,
        binding,
        role_verbs,
        namespace_name,
    })
}

async fn tenancy_snapshot_for_principal(
    node: &Node,
    principal_id: uuid::Uuid,
) -> Option<(Option<BindingView>, Option<u16>, Option<String>)> {
    let cp = node.controlplane.read().await.clone()?;
    let snapshot = cp.cluster_snapshot();
    let binding = snapshot.tenancy_bindings.get(&principal_id).cloned()?;
    let role_verbs = snapshot
        .tenancy_roles
        .get(&binding.role_name)
        .map(|r| r.verbs);
    let namespace_name = binding.namespace_id.and_then(|id| {
        cp.tenancy_namespaces()
            .into_iter()
            .find(|r| r.id == id && !r.deleted)
            .map(|r| r.name)
    });
    Some((
        Some(BindingView {
            role_name: binding.role_name,
            namespace_id: binding.namespace_id,
        }),
        role_verbs,
        namespace_name,
    ))
}

pub fn nav_affordances(grant: &EffectiveGrant) -> NavAffordances {
    let aff = affordances_for_grant(grant);
    NavAffordances {
        metrics_read: aff.metrics_read,
        audit_read: aff.audit_read,
        browse: aff.browse,
    }
}

pub fn affordances_from_grant(grant: &EffectiveGrant) -> Affordances {
    affordances_for_grant(grant)
}

pub fn grant_namespace_scoped(grant: &EffectiveGrant) -> bool {
    grant.namespace_scoped()
}

pub fn ui_principal_from_grant(grant: &EffectiveGrant) -> spacestorage_admin_ui::UiPrincipal {
    use spacestorage_authz::Verb;
    if grant.cluster_admin {
        return spacestorage_admin_ui::UiPrincipal::cluster_admin(grant.login.clone());
    }
    let Some(ns) = grant.namespace_name.clone() else {
        return spacestorage_admin_ui::UiPrincipal::unprivileged(grant.login.clone());
    };
    let mut p = spacestorage_admin_ui::UiPrincipal::unprivileged(grant.login.clone());
    p.namespace_admin = vec![ns.clone()];
    if grant.has_verb(Verb::READ) {
        p.read_containers.push(ns.clone());
    }
    if grant.has_verb(Verb::WRITE) {
        p.write_containers.push(ns.clone());
    }
    if grant.has_verb(Verb::CREATE) {
        p.create_namespaces.push(ns);
    }
    p
}

pub fn console_authz_from_grant(grant: &EffectiveGrant) -> spacestorage_admin_ui::ConsoleAuthz {
    let mut authz = ui_principal_from_grant(grant).console_authz();
    if grant.cluster_admin {
        authz.verb_bits = spacestorage_authz::Verb::ALL.bits();
    } else {
        authz.verb_bits = grant.verbs;
    }
    authz
}

pub async fn ui_session_grant(
    node: &Node,
    headers: &axum::http::HeaderMap,
) -> Option<(spacestorage_admin_ui::UiPrincipal, EffectiveGrant)> {
    node.install_session_hmac_key().await;
    let tok = node
        .config
        .load()
        .admin_token_file
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default();
    let caller = super::session_auth::auth_read(headers, node, tok.trim())
        .await
        .ok()?;
    let grant = effective_grant_for_caller(node, &caller).await?;
    Some((ui_principal_from_grant(&grant), grant))
}
