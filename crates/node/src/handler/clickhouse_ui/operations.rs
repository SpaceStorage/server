//! Cluster, activity, system tables and permissions (`FR-CH-229`–`FR-CH-232`).
//!
//! Every panel is one bounded read of a live engine table on the caller's own
//! session, so the engine's tenant filter is the filter the panel shows:
//! `system.clusters` names hosts and shards (cluster metadata, never a tenant
//! object), `system.replicas` / `system.replication_queue` /
//! `system.distributed_ddl_queue` are table-scoped to the tenant,
//! `system.merges` / `system.mutations` / `system.processes` come from the live
//! registries, and `system.metrics` is the engine's own resource counters.
//!
//! Cancellation (`FR-CH-230`) is authorized by the same session that runs SQL:
//! the console resolves the live `system.processes` row inside its tenant
//! first, a tenant principal may only cancel its own login, and the cancel then
//! flips that statement's token — the exact effect of a client disconnect.
//! `KILL QUERY` does not exist in this build, so the panel does not offer it.

use serde_json::{Value, json};

use super::{
    CH_UI_DEFAULT_ACTIVITY_ROWS, CH_UI_DEFAULT_SYSTEM_ROWS, CH_UI_MAX_ACTIVITY_ROWS,
    CH_UI_MAX_SYSTEM_ROWS, ChUiError, ChUiScope, ChUiService, CancelQueryRequest, quote_string,
};
use spacestorage_admin_ui::UiPrincipal;

/// Activity page size, refused by name when a caller asks for more.
fn activity_limit(limit: Option<usize>) -> Result<usize, ChUiError> {
    let limit = limit.unwrap_or(CH_UI_DEFAULT_ACTIVITY_ROWS);
    if limit == 0 || limit > CH_UI_MAX_ACTIVITY_ROWS {
        return Err(ChUiError::Bound {
            what: "activity rows",
            requested: limit as u64,
            max: CH_UI_MAX_ACTIVITY_ROWS as u64,
        });
    }
    Ok(limit)
}

/// System-table page size, refused by name when a caller asks for more.
fn system_limit(limit: Option<usize>) -> Result<usize, ChUiError> {
    let limit = limit.unwrap_or(CH_UI_DEFAULT_SYSTEM_ROWS);
    if limit == 0 || limit > CH_UI_MAX_SYSTEM_ROWS {
        return Err(ChUiError::Bound {
            what: "system table rows",
            requested: limit as u64,
            max: CH_UI_MAX_SYSTEM_ROWS as u64,
        });
    }
    Ok(limit)
}

/// The `014` verb bitmask as its declared names, in `Verb` declaration order.
fn verb_names(bits: u16) -> Vec<&'static str> {
    use spacestorage_authz::Verb;
    const NAMED: [(Verb, &str); 11] = [
        (Verb::CLUSTER_ADMIN, "cluster_admin"),
        (Verb::NAMESPACE_ADMIN, "namespace_admin"),
        (Verb::READ, "read"),
        (Verb::WRITE, "write"),
        (Verb::CREATE, "create"),
        (Verb::DROP, "drop"),
        (Verb::CONFIGURE, "configure"),
        (Verb::REPLICATE, "replicate"),
        (Verb::MIGRATE, "migrate"),
        (Verb::AUDIT_READ, "audit_read"),
        (Verb::METRICS_READ, "metrics_read"),
    ];
    let mask = Verb::from_bits(bits);
    NAMED
        .iter()
        .filter(|(verb, _)| mask.bits() & verb.bits() != 0)
        .map(|(_, name)| *name)
        .collect()
}

/// One replica's health, derived from the engine's own `system.replicas` row.
/// Nothing here is a guess: `readonly`, `queue_size` and `absolute_delay` are
/// the replica's live counters.
fn replica_state(row: &Value) -> &'static str {
    let readonly = row.get("is_readonly").and_then(Value::as_u64).unwrap_or(0);
    let queued = row.get("queue_size").and_then(Value::as_u64).unwrap_or(0);
    let delay = row
        .get("absolute_delay")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    if readonly > 0 {
        "readonly"
    } else if queued > 0 || delay > 0.0 {
        "lagging"
    } else {
        "ok"
    }
}

/// Cluster topology, replica health and the two durable replication queues.
pub(crate) async fn cluster(
    service: &ChUiService,
    principal: &UiPrincipal,
    scope: &ChUiScope,
) -> Result<Value, ChUiError> {
    service.refuse_cluster_panel(principal)?;
    let mut session = service.session(principal, scope)?;
    let limit = CH_UI_DEFAULT_SYSTEM_ROWS;
    let clusters = service
        .rows(
            &mut session,
            &format!(
                "SELECT * FROM system.clusters \
                 ORDER BY cluster, shard_num, replica_num LIMIT {limit}"
            ),
        )
        .await?;
    let replicas = service
        .rows(
            &mut session,
            &format!(
                "SELECT * FROM system.replicas \
                 ORDER BY database, table, replica_name LIMIT {limit}"
            ),
        )
        .await?;
    let queue = service
        .rows(
            &mut session,
            &format!(
                "SELECT * FROM system.replication_queue \
                 ORDER BY database, table, create_time LIMIT {limit}"
            ),
        )
        .await?;
    let ddl_queue = service
        .rows(
            &mut session,
            &format!(
                "SELECT * FROM system.distributed_ddl_queue \
                 ORDER BY query_create_time LIMIT {limit}"
            ),
        )
        .await?;

    let replica_health: Vec<Value> = replicas
        .rows
        .iter()
        .map(|row| {
            json!({
                "database": row.get("database").cloned().unwrap_or(Value::Null),
                "table": row.get("table").cloned().unwrap_or(Value::Null),
                "replica_name": row.get("replica_name").cloned().unwrap_or(Value::Null),
                "state": replica_state(row),
                "queue_size": row.get("queue_size").cloned().unwrap_or(Value::Null),
                "absolute_delay": row.get("absolute_delay").cloned().unwrap_or(Value::Null),
                "active_replicas": row.get("active_replicas").cloned().unwrap_or(Value::Null),
                "total_replicas": row.get("total_replicas").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    let health = if replicas.rows.is_empty() {
        "no_replicas"
    } else if replica_health
        .iter()
        .all(|row| row["state"].as_str() == Some("ok"))
    {
        "ok"
    } else {
        "degraded"
    };
    Ok(json!({
        "clusters": clusters.rows,
        "replicas": replicas.rows,
        "replica_health": replica_health,
        "replication_queue": queue.rows,
        "distributed_ddl_queue": ddl_queue.rows,
        "health": health,
        "limit": limit,
    }))
}

/// Live merges, mutations, running statements and the engine's own resource
/// counters, each a bounded page of a real `system.*` table.
pub(crate) async fn activity(
    service: &ChUiService,
    principal: &UiPrincipal,
    scope: &ChUiScope,
    limit: Option<usize>,
) -> Result<Value, ChUiError> {
    service.refuse_cluster_panel(principal)?;
    let limit = activity_limit(limit)?;
    let login = service.login_for(principal)?;
    let mut session = service.session(principal, scope)?;
    let merges = service
        .rows(
            &mut session,
            &format!(
                "SELECT * FROM system.merges ORDER BY elapsed DESC LIMIT {limit}"
            ),
        )
        .await?;
    let mutations = service
        .rows(
            &mut session,
            &format!(
                "SELECT * FROM system.mutations ORDER BY create_time DESC LIMIT {limit}"
            ),
        )
        .await?;
    // A tenant principal sees only its own running statements, exactly like the
    // history panel; a cluster admin sees every statement in the namespace.
    let process_filter = if principal.cluster_admin {
        String::new()
    } else {
        format!("WHERE user = {} ", quote_string(&login))
    };
    let processes = service
        .rows(
            &mut session,
            &format!(
                "SELECT query_id, user, tenant, elapsed, read_rows, read_bytes, \
                 memory_usage, is_cancelled, query FROM system.processes \
                 {process_filter}ORDER BY elapsed DESC LIMIT {limit}"
            ),
        )
        .await?;
    let metrics = service
        .rows(
            &mut session,
            &format!(
                "SELECT metric, value, description FROM system.metrics \
                 ORDER BY metric LIMIT {limit}"
            ),
        )
        .await?;

    // Totals are sums over the rows this page returned, never a node-wide
    // claim: the label says so.
    let sum = |field: &str| -> u64 {
        processes
            .rows
            .iter()
            .map(|row| row.get(field).and_then(Value::as_u64).unwrap_or(0))
            .sum()
    };
    let cancellable: Vec<Value> = processes
        .rows
        .iter()
        .filter(|row| {
            principal.cluster_admin
                || row.get("user").and_then(Value::as_str) == Some(login.as_str())
        })
        .map(|row| row.get("query_id").cloned().unwrap_or(Value::Null))
        .collect();
    Ok(json!({
        "merges": merges.rows,
        "mutations": mutations.rows,
        "processes": processes.rows,
        "metrics": metrics.rows,
        "totals": {
            "scope": "the returned page of system.processes",
            "processes": processes.rows.len(),
            "read_rows": sum("read_rows"),
            "read_bytes": sum("read_bytes"),
            "memory_usage": sum("memory_usage"),
        },
        "cancellable": cancellable,
        "actions": ["cancel"],
        "limit": limit,
    }))
}

/// Cancel one live statement, authorized against the caller's own live
/// `system.processes` row.
pub(crate) async fn cancel(
    service: &ChUiService,
    principal: &UiPrincipal,
    scope: &ChUiScope,
    request: &CancelQueryRequest,
) -> Result<Value, ChUiError> {
    service.refuse_cluster_panel(principal)?;
    let query_id = request.query_id.trim();
    if query_id.is_empty() {
        return Err(ChUiError::Invalid("a query id is required".into()));
    }
    let login = service.login_for(principal)?;
    let mut session = service.session(principal, scope)?;
    let live = service
        .rows(
            &mut session,
            &format!(
                "SELECT query_id, user, tenant, elapsed, query FROM system.processes \
                 WHERE query_id = {} LIMIT 1",
                quote_string(query_id)
            ),
        )
        .await?;
    let Some(row) = live.rows.into_iter().next() else {
        return Err(ChUiError::UnknownObject(format!(
            "statement {query_id} is not running in this tenant"
        )));
    };
    let owner = row
        .get("user")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if !principal.cluster_admin && owner != login {
        return Err(ChUiError::Forbidden(format!(
            "statement {query_id} belongs to {owner}; a tenant session may only \
             cancel its own statements"
        )));
    }
    // `system.processes` is a live registry: the statement may have finished
    // between the read and the flip, and that is a named miss, not a success.
    if !service.columnar().cancel_process(query_id) {
        return Err(ChUiError::UnknownObject(format!(
            "statement {query_id} finished before the cancel reached it"
        )));
    }
    Ok(json!({
        "query_id": query_id,
        "user": owner,
        "cancelled": true,
        "effect": "the statement's cancel token is set; it stops at its next cancellation point",
    }))
}

/// One bounded page of a live `system.*` table.
pub(crate) async fn system_table(
    service: &ChUiService,
    principal: &UiPrincipal,
    scope: &ChUiScope,
    table: &str,
    limit: Option<usize>,
) -> Result<Value, ChUiError> {
    service.refuse_cluster_panel(principal)?;
    let table = table.trim();
    if table.is_empty() {
        return Err(ChUiError::Invalid("a system table name is required".into()));
    }
    // A `system.*` name is an identifier, never an expression: refuse anything
    // that could compose a second statement or a qualified name, then let the
    // engine decide whether the table exists (`48` unbuilt, `60` unknown).
    if !table
        .chars()
        .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_')
        || table.starts_with(|ch: char| ch.is_ascii_digit())
    {
        return Err(ChUiError::Invalid(format!(
            "system.{table} is not a system table name"
        )));
    }
    let limit = system_limit(limit)?;
    let login = service.login_for(principal)?;
    let mut session = service.session(principal, scope)?;
    let filter = if principal.cluster_admin {
        String::new()
    } else if table == "query_log" || table == "processes" {
        format!("WHERE user = {} ", quote_string(&login))
    } else {
        String::new()
    };
    let rows = service
        .rows(
            &mut session,
            &format!("SELECT * FROM system.{table} {filter}LIMIT {limit}"),
        )
        .await?;
    let truncated = rows.rows.len() == limit;
    Ok(json!({
        "table": table,
        "limit": limit,
        "rows": rows.rows,
        "columns": rows.columns,
        "row_count": rows.rows.len(),
        "truncated": truncated,
        "truncation_note": if truncated {
            Some(format!(
                "the page hit the {limit}-row limit; the table may hold more"
            ))
        } else {
            None
        },
    }))
}

/// The caller's real `014` rights and tenancy role bits, plus the declared
/// settings the engine exposes.
pub(crate) async fn permissions(
    service: &ChUiService,
    principal: &UiPrincipal,
    scope: &ChUiScope,
) -> Result<Value, ChUiError> {
    let limit = system_limit(None)?;
    let login = service.login_for(principal)?;
    let mut session = service.session(principal, scope)?;
    let settings = service
        .rows(
            &mut session,
            &format!("SELECT * FROM system.settings ORDER BY name LIMIT {limit}"),
        )
        .await?;
    let role = service.tenancy().and_then(|tenancy| {
        let roles = tenancy.roles.lock();
        roles.get(&login).map(|role| {
            json!({
                "name": role.name,
                "scope_kind": format!("{:?}", role.scope_kind).to_ascii_lowercase(),
                "verbs": verb_names(role.verbs),
                "verbs_bits": role.verbs,
                "containers": role.container_ids,
            })
        })
    });
    Ok(json!({
        "login": login,
        "session": {
            "cluster_admin": principal.cluster_admin,
            "metrics_read_cluster": principal.metrics_read_cluster,
            "namespace_admin": principal.namespace_admin,
            "write_containers": principal.write_containers,
            "read_containers": principal.read_containers,
            "create_namespaces": principal.create_namespaces,
        },
        "tenancy_role": role,
        "settings": settings.rows,
        "settings_limit": limit,
        // No grant rows are invented. `system.grants` / `system.users` /
        // `system.roles` are not built, and the same engine answers `48` by
        // name for them on `/v1/ch/system?table=grants`.
        "grant_source": "014 session principal + tenancy role",
        "grant_note": "system.grants, system.users and system.roles are not built \
                       in this engine (48 NOT_IMPLEMENTED by name); the rights shown \
                       are the caller's own 014 session and tenancy role, not a grant table",
        "unbuilt_grant_tables": ["grants", "users", "roles"],
    }))
}
