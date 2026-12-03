//! The read-only `_plugins/_security/*` subset (`T191`; `FR-OS-1406/1613`).
//!
//! Every page is backed by the native stores: roles and mappings come from the
//! [`spacestorage_search::security::RoleRegistry`], users from the shared `014`
//! [`spacestorage_authz::PrincipalStore`], the account page from the caller's
//! authenticated principal, and the audit page from the native
//! [`spacestorage_search::security::AuditSink`]. A documented page with no
//! native backing is refused by name in the router (`OS-D13-002`); it never
//! answers an empty `200`.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};
use spacestorage_search::security::{AuditDomain, Role, SecurityModel};

use crate::http::errors::HttpError;
use crate::routes::{RouteContext, RouteReply};

fn model<'a>(context: &'a RouteContext<'_>) -> Result<&'a SecurityModel, HttpError> {
    context.session.security.as_deref().ok_or_else(|| {
        HttpError::unsupported_operation(
            "the read-only security API needs a wired identity store; this node serves the \
             compatibility credential only",
        )
    })
}

fn roles_document(role: &Role) -> Value {
    role.to_json()
}

/// `GET /_plugins/_security/api/roles`.
pub fn roles(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let model = model(context)?;
    let mut object = Map::new();
    for role in model.roles().roles() {
        object.insert(role.name.clone(), roles_document(&role));
    }
    Ok(RouteReply::json(200, Value::Object(object)))
}

/// `GET /_plugins/_security/api/roles/{name}`.
pub fn role(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let model = model(context)?;
    let name = context
        .params
        .get("name")
        .ok_or_else(|| HttpError::bad_request("the route has no {name} capture"))?;
    match model.roles().get(name) {
        Some(role) => {
            let mut object = Map::new();
            object.insert(role.name.clone(), roles_document(&role));
            Ok(RouteReply::json(200, Value::Object(object)))
        }
        None => Err(HttpError::resource_not_found("role", name)),
    }
}

/// `GET /_plugins/_security/api/rolesmapping` — the same registry, inverted to
/// the documented role → users shape.
pub fn role_mappings(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let model = model(context)?;
    let mut by_role: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (login, roles) in model.roles().mappings() {
        for role in roles {
            by_role.entry(role).or_default().insert(login.clone());
        }
    }
    let mut object = Map::new();
    for (role, users) in by_role {
        object.insert(
            role,
            json!({
                "users": users.into_iter().collect::<Vec<_>>(),
                "backend_roles": [],
                "hosts": [],
                "and_backend_roles": [],
            }),
        );
    }
    Ok(RouteReply::json(200, Value::Object(object)))
}

/// `GET /_plugins/_security/api/internalusers` — the shared `014` records, with
/// the roles the registry resolves for each login.
pub fn users(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let model = model(context)?;
    let mut object = Map::new();
    for record in model.principals().list() {
        let login = record.login.as_str();
        object.insert(
            login.to_string(),
            json!({
                "reserved": record.bootstrap,
                "hidden": false,
                "backend_roles": [],
                "attributes": {
                    "credential_generation": record.credential_generation,
                },
                "opendistro_security_roles": model.roles().roles_for(login),
                "static": false,
                "enabled": record.enabled,
            }),
        );
    }
    Ok(RouteReply::json(200, Value::Object(object)))
}

/// `GET /_security/_authenticate`, `GET /_plugins/_security/authinfo` and
/// `GET /_plugins/_security/api/account` — the resolved privileges of the
/// authenticated caller (`FR-OS-1402`).
pub fn account(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let model = model(context)?;
    let principal = context
        .session
        .security_principal
        .as_ref()
        .ok_or_else(|| HttpError::security("missing authentication credentials for REST request"))?;
    let mut cluster: BTreeSet<String> = BTreeSet::new();
    let mut index = Vec::new();
    for name in &principal.roles {
        if let Some(role) = model.roles().get(name) {
            let document = role.to_json();
            if let Some(entries) = document["cluster_permissions"].as_array() {
                for entry in entries {
                    if let Some(text) = entry.as_str() {
                        cluster.insert(text.to_string());
                    }
                }
            }
            if let Some(entries) = document["index_permissions"].as_array() {
                index.extend(entries.iter().cloned());
            }
        }
    }
    Ok(RouteReply::json(
        200,
        json!({
            "user_name": principal.login,
            "roles": principal.roles,
            "backend_roles": [],
            "requested_tenant": null,
            "tenants": {},
            "cluster_permissions": cluster.into_iter().collect::<Vec<_>>(),
            "index_permissions": index,
            "credential": principal.kind.name(),
        }),
    ))
}

/// `GET /_plugins/_security/api/audit[?domain=...]` — the native audit sink,
/// mapped onto the documented endpoint (`FR-OS-1405`).
pub fn audit(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["domain"])?;
    let model = model(context)?;
    let domain = match context.query.get("domain") {
        None => None,
        Some(raw) => Some(AuditDomain::parse(raw).ok_or_else(|| {
            HttpError::bad_request(format!(
                "parameter [domain] is not one of the fourteen audit domains, got [{raw}]"
            ))
        })?),
    };
    Ok(RouteReply::json(200, model.audit().to_json(domain)))
}
