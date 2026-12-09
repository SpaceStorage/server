//! `CREATE`/`DROP` execution (`025` T102).
//!
//! A `CREATE` is durable before it is visible: `CCP1 CreateTable` reaches
//! `fdatasync` (S13), then the catalog gains the descriptor, then the runtime is
//! registered. A `DROP` is a durable tombstone (S14) before the catalog entry
//! disappears; removing the directory afterwards is best effort because the
//! tombstone already makes replay ignore the table.

use spacestorage_query::capability::ColumnarResult;
use spacestorage_query::columnar_ir::{ColumnarTableInfo, PartitionSpec};
use spacestorage_query::relational::{
    AlterOp, DdlNode, DdlOp, Expr, LiteralValue, RelationalPlan,
};
use spacestorage_query::{CancelToken, ExecError};

use crate::engine::ColumnarEngine;
use crate::error::ColumnarError;
use crate::plain::is_w1_domain;

/// The ClickHouse code for "table already exists".
const TABLE_ALREADY_EXISTS: u16 = 57;

pub async fn execute(
    engine: &ColumnarEngine,
    plan: &RelationalPlan,
    ddl: &DdlNode,
    cancel: &CancelToken,
) -> Result<ColumnarResult, ExecError> {
    if cancel.is_cancelled() {
        return Err(ExecError::Cancelled);
    }
    match &ddl.op {
        DdlOp::Create {
            info,
            if_not_exists,
        } => create(engine, plan, info, *if_not_exists, cancel).await,
        DdlOp::CreateView {
            info,
            if_not_exists,
            or_replace,
        } => {
            create_view(
                engine,
                plan,
                info,
                *if_not_exists,
                *or_replace,
                cancel,
            )
            .await
        }
        DdlOp::CreateMaterializedView {
            info,
            source,
            target,
            if_not_exists,
            or_replace,
            ..
        } => {
            create_materialized_view(
                engine,
                plan,
                info,
                source,
                target,
                *if_not_exists,
                *or_replace,
                cancel,
            )
            .await
        }
        DdlOp::Drop {
            database,
            table,
            if_exists,
        } => drop_table(
            engine,
            plan,
            database.as_deref(),
            table,
            *if_exists,
            cancel,
        )
        .await,
        DdlOp::Alter { info, commands } => alter(engine, plan, info, commands, cancel).await,
        DdlOp::Truncate {
            database,
            table,
            if_exists,
        } => {
            engine
                .execute_truncate(
                    &plan.namespace,
                    database.as_deref(),
                    table,
                    *if_exists,
                    cancel,
                )
                .await?;
            Ok(done("truncate"))
        }
        DdlOp::RenameTables { pairs } => {
            rename(engine, plan, pairs, cancel).await
        }
        DdlOp::ExchangeTables { first, second } => {
            exchange(engine, plan, first, second, cancel).await
        }
        DdlOp::CreateDictionary {
            info,
            if_not_exists,
        } => create_dictionary(engine, plan, info, *if_not_exists, cancel).await,
        DdlOp::ReloadDictionary { database, table } => {
            reload_dictionary(engine, plan, database.as_deref(), table, cancel).await
        }
        DdlOp::CreateIndex {
            database,
            table,
            name,
            column,
            index_type,
            granularity,
            if_not_exists,
        } => {
            create_index(
                engine,
                plan,
                database.as_deref(),
                table,
                name,
                *column,
                index_type,
                *granularity,
                *if_not_exists,
                cancel,
            )
            .await
        }
    }
}

/// `RENAME TABLE` (`T158a`): durable record first, then one atomic catalog swap.
async fn rename(
    engine: &ColumnarEngine,
    plan: &RelationalPlan,
    pairs: &[spacestorage_query::relational::RenameTableOp],
    cancel: &CancelToken,
) -> Result<ColumnarResult, ExecError> {
    if cancel.is_cancelled() {
        return Err(ExecError::Cancelled);
    }
    engine
        .execute_rename(&plan.namespace, pairs, cancel)
        .await?;
    Ok(done("rename"))
}

/// `EXCHANGE TABLES` (`T158a`): durable record first, then one atomic swap.
async fn exchange(
    engine: &ColumnarEngine,
    plan: &RelationalPlan,
    first: &spacestorage_query::relational::TableIdentity,
    second: &spacestorage_query::relational::TableIdentity,
    cancel: &CancelToken,
) -> Result<ColumnarResult, ExecError> {
    if cancel.is_cancelled() {
        return Err(ExecError::Cancelled);
    }
    engine
        .execute_exchange(&plan.namespace, first, second, cancel)
        .await?;
    Ok(done("exchange"))
}

/// `ALTER TABLE … UPDATE|DELETE|MATERIALIZE TTL` (`T155`/`T156`) and the
/// partition operations (`T158a`/`T158f`).
async fn alter(
    engine: &ColumnarEngine,
    plan: &RelationalPlan,
    info: &ColumnarTableInfo,
    commands: &[AlterOp],
    cancel: &CancelToken,
) -> Result<ColumnarResult, ExecError> {
    let database = if info.database.is_empty() {
        plan.database.clone().unwrap_or_else(|| "default".into())
    } else {
        info.database.clone()
    };
    let existing = engine
        .catalog()
        .lookup(&plan.namespace, Some(&database), &info.name)?;

    for command in commands.iter().filter(|command| is_projection_op(command)) {
        engine
            .execute_projection_op(&existing, command, cancel)
            .await?;
    }
    // An ADD/DROP changed the descriptor; later commands in the same statement
    // address the current one.
    let existing = engine
        .catalog()
        .lookup(&plan.namespace, Some(&database), &info.name)?;

    for command in commands.iter().filter(|command| is_partition_op(command)) {
        crate::partition_ops::execute(engine, &existing, command, cancel).await?;
    }
    let row_commands: Vec<AlterOp> = commands
        .iter()
        .filter(|command| !is_partition_op(command) && !is_projection_op(command))
        .cloned()
        .collect();
    if !row_commands.is_empty() {
        let text = render_alter(&existing, &row_commands);
        engine
            .execute_alter(&existing, &row_commands, text, cancel)
            .await?;
    }
    Ok(done("alter"))
}

fn is_partition_op(command: &AlterOp) -> bool {
    matches!(
        command,
        AlterOp::MovePartition { .. }
            | AlterOp::DetachPartition { .. }
            | AlterOp::DropPartition { .. }
            | AlterOp::AttachPartition { .. }
            | AlterOp::ReplacePartition { .. }
            | AlterOp::FetchPartition { .. }
    )
}

/// A projection command owns its own durable descriptor/part path and never
/// travels the row-mutation or partition machinery (`T200`).
fn is_projection_op(command: &AlterOp) -> bool {
    matches!(command, AlterOp::Projection { .. })
}

fn render_alter(info: &ColumnarTableInfo, commands: &[AlterOp]) -> String {
    let mut parts = Vec::with_capacity(commands.len());
    for command in commands {
        match command {
            AlterOp::Update {
                assignments,
                predicate,
                ..
            } => {
                let sets = assignments
                    .iter()
                    .map(|(column, expr)| format!("{} = {}", column.name, render_expr(expr)))
                    .collect::<Vec<_>>()
                    .join(", ");
                match predicate {
                    Some(predicate) => {
                        parts.push(format!("UPDATE {sets} WHERE {}", render_expr(predicate)))
                    }
                    None => parts.push(format!("UPDATE {sets}")),
                }
            }
            AlterOp::Delete { predicate, .. } => {
                parts.push(format!("DELETE WHERE {}", render_expr(predicate)));
            }
            AlterOp::MaterializeTtl => parts.push("MATERIALIZE TTL".into()),
            AlterOp::MovePartition { .. } => parts.push("MOVE PARTITION".into()),
            AlterOp::DetachPartition { .. } => parts.push("DETACH PARTITION".into()),
            AlterOp::DropPartition { .. } => parts.push("DROP PARTITION".into()),
            AlterOp::AttachPartition { .. } => parts.push("ATTACH PARTITION".into()),
            AlterOp::ReplacePartition { .. } => parts.push("REPLACE PARTITION".into()),
            AlterOp::FetchPartition { .. } => parts.push("FETCH PARTITION".into()),
            AlterOp::Projection { action, name, .. } => parts.push(match action {
                spacestorage_query::relational::ProjectionOp::Add => {
                    format!("ADD PROJECTION {name}")
                }
                spacestorage_query::relational::ProjectionOp::Drop => {
                    format!("DROP PROJECTION {name}")
                }
                spacestorage_query::relational::ProjectionOp::Materialize => {
                    format!("MATERIALIZE PROJECTION {name}")
                }
                spacestorage_query::relational::ProjectionOp::Clear => {
                    format!("CLEAR PROJECTION {name}")
                }
            }),
            AlterOp::ModifyColumn { column, to, .. } => parts.push(format!(
                "MODIFY COLUMN {} {}",
                column.name,
                to.clickhouse_type_name()
            )),
        }
    }
    format!(
        "ALTER TABLE {}.{} {}",
        info.database,
        info.name,
        parts.join(", ")
    )
}

fn render_expr(expr: &Expr) -> String {
    match expr {
        Expr::Column(column) => column.name.clone(),
        Expr::Literal(LiteralValue::UInt(value)) => value.to_string(),
        Expr::Literal(LiteralValue::Int(value)) => value.to_string(),
        Expr::Literal(LiteralValue::Float(value)) => value.to_string(),
        Expr::Literal(LiteralValue::String(value)) => format!("'{value}'"),
        Expr::Literal(LiteralValue::FixedString(value)) => {
            format!("'{}'", String::from_utf8_lossy(value))
        }
        Expr::Literal(LiteralValue::Date(value)) => value.to_string(),
        Expr::Literal(LiteralValue::DateTime(value)) => value.to_string(),
        other => format!("{other:?}"),
    }
}

async fn create(
    engine: &ColumnarEngine,
    plan: &RelationalPlan,
    info: &ColumnarTableInfo,
    if_not_exists: bool,
    cancel: &CancelToken,
) -> Result<ColumnarResult, ExecError> {
    validate_create(info)?;
    // `025` W7 `T219`: an encrypted table without a configured cipher must never
    // be created, or the first write would either fail late or (worse) land in
    // cleartext. Refuse at `CREATE` by name.
    if ColumnarEngine::is_encrypted_table(info) && engine.config().cipher.is_none() {
        return Err(ColumnarError::refused(
            48,
            "part_encryption",
            format!(
                "table {} declares SETTINGS encrypted = 1 but this node has no part cipher",
                info.name
            ),
        )
        .into());
    }
    let database = if info.database.is_empty() {
        plan.database.clone().unwrap_or_else(|| "default".into())
    } else {
        info.database.clone()
    };
    // `Buffer` must name an existing target with a compatible structure; the
    // check needs the live catalog, so it lives here rather than in the pure
    // `validate_create`.
    if info.engine.eq_ignore_ascii_case("buffer") {
        validate_buffer_target(engine, plan, info, &database)?;
    }
    if engine.catalog().contains(&plan.namespace, Some(&database), &info.name) {
        if if_not_exists {
            return Ok(done("create"));
        }
        return Err(ColumnarError::refused(
            TABLE_ALREADY_EXISTS,
            "table_already_exists",
            info.name.clone(),
        )
        .into());
    }
    if cancel.is_cancelled() {
        return Err(ExecError::Cancelled);
    }

    let mut descriptor = info.clone();
    descriptor.namespace = plan.namespace.clone();
    descriptor.database = database.clone();
    descriptor.schema_version = 1;
    descriptor.source = spacestorage_query::columnar_ir::TableSource::User {
        database: database.clone(),
        table: descriptor.name.clone(),
    };
    if descriptor.create_query.is_empty() {
        descriptor.create_query = render_create(&descriptor);
    }

    // `025` W4 `FR-CH-104/154`: a replicated engine declares a replication
    // group in the control plane. Plan-time validation already refused a bad
    // path/replica; registration re-checks the live state (a concurrent writer
    // may have claimed the path) and must succeed before anything is durable.
    // The group also *is* the table identity: every replica derives the same
    // `table_id`, so a transferred part keeps its footer binding.
    let mut table_id = uuid::Uuid::now_v7();
    if let Some(declaration) = spacestorage_query::distributed::ReplicationDeclaration::parse(
        &descriptor.engine,
        &descriptor.engine_args(),
    )? {
        let source = engine.topology_source().ok_or_else(|| {
            spacestorage_query::distributed::replication_refusal(
                "replication_unavailable",
                "this node has no control-plane topology",
            )
        })?;
        let target = source
            .register_replication(&declaration, &database, &descriptor.name)
            .await?;
        table_id = spacestorage_query::distributed::replication_table_id(&target.group);
    }
    descriptor.table_id = table_id;

    // Durable definition first (S13 lives inside `append_create`).
    engine.append_create(&descriptor).await?;

    if !engine.catalog().create(&plan.namespace, descriptor.clone())? {
        // Another writer won the race after our check; the durable record is
        // harmless replay state, but this statement did not create the table.
        if if_not_exists {
            return Ok(done("create"));
        }
        return Err(ColumnarError::refused(
            TABLE_ALREADY_EXISTS,
            "table_already_exists",
            descriptor.name.clone(),
        )
        .into());
    }

    // T243: table-directory creation is blocking IO; the seam owns it.
    let table_dir = engine.table_dir(descriptor.table_id);
    spacestorage_storage::blocking::offload(engine.seam_log(), "columnar_ddl_dir", move || {
        std::fs::create_dir_all(&table_dir)
    })
    .await
    .map_err(|error| ColumnarError::Storage(error.to_string()))?
    .map_err(ColumnarError::from)?;
    // Registers the runtime (empty manifest) so the first insert can allocate
    // part sequences without re-reading from a directory that does not exist yet.
    engine.runtime(&descriptor).await?;
    Ok(done("create"))
}

/// `CREATE [OR REPLACE] VIEW … AS SELECT …` (`T192`, `FR-CH-155`). A view is a
/// catalog descriptor: it owns no directory, runtime or parts. The canonical
/// `AS SELECT` text and the declared security model are already in the
/// descriptor; this function only makes the definition durable.
async fn create_view(
    engine: &ColumnarEngine,
    plan: &RelationalPlan,
    info: &ColumnarTableInfo,
    if_not_exists: bool,
    or_replace: bool,
    cancel: &CancelToken,
) -> Result<ColumnarResult, ExecError> {
    if info.view_query().is_none() {
        return Err(ColumnarError::not_implemented(
            "create_view",
            format!("view {} has no stored query", info.name),
        )
        .into());
    }
    persist_virtual(
        engine,
        plan,
        info,
        if_not_exists,
        or_replace,
        cancel,
    )
    .await
}

/// `CREATE MATERIALIZED VIEW … TO target AS SELECT …` (`T193`,
/// `FR-CH-156/158`). The trigger plan is already lowered into the descriptor by
/// the binder; the live target is re-checked here because it could have been
/// dropped between planning and execution.
async fn create_materialized_view(
    engine: &ColumnarEngine,
    plan: &RelationalPlan,
    info: &ColumnarTableInfo,
    source: &str,
    target: &str,
    if_not_exists: bool,
    or_replace: bool,
    cancel: &CancelToken,
) -> Result<ColumnarResult, ExecError> {
    if info.mv_plan().is_none() {
        return Err(ColumnarError::not_implemented(
            "create_materialized_view",
            format!("materialized view {} has no lowered trigger plan", info.name),
        )
        .into());
    }
    if source == target {
        return Err(ColumnarError::not_implemented(
            "create_materialized_view",
            format!("materialized view target {target} must differ from its source"),
        )
        .into());
    }
    let (target_database, target_table) = split_qualified(target);
    let live_target = engine
        .catalog()
        .lookup(&plan.namespace, Some(target_database), target_table)?;
    if spacestorage_query::columnar_ir::is_virtual_engine(&live_target.engine) {
        return Err(ColumnarError::not_implemented(
            "create_materialized_view",
            format!(
                "materialized view target {target} is a {}",
                live_target.engine
            ),
        )
        .into());
    }
    persist_virtual(
        engine,
        plan,
        info,
        if_not_exists,
        or_replace,
        cancel,
    )
    .await
}

/// Split a canonical `db.table` name. The binder only stores canonical names.
fn split_qualified(name: &str) -> (&str, &str) {
    match name.split_once('.') {
        Some((database, table)) => (database, table),
        None => ("default", name),
    }
}

/// The shared durable path for `View`/`MaterializedView`: no directory and no
/// runtime, one `CCP1 CreateTable` record, then one catalog write.
async fn persist_virtual(
    engine: &ColumnarEngine,
    plan: &RelationalPlan,
    info: &ColumnarTableInfo,
    if_not_exists: bool,
    or_replace: bool,
    cancel: &CancelToken,
) -> Result<ColumnarResult, ExecError> {
    let database = if info.database.is_empty() {
        plan.database.clone().unwrap_or_else(|| "default".into())
    } else {
        info.database.clone()
    };
    let existing = match engine
        .catalog()
        .lookup(&plan.namespace, Some(&database), &info.name)
    {
        Ok(descriptor) => Some(descriptor),
        Err(error) if error.code() == 60 => None,
        Err(error) => return Err(error.into()),
    };
    if let Some(existing) = &existing {
        if if_not_exists {
            return Ok(done("create"));
        }
        if !or_replace {
            return Err(ColumnarError::refused(
                TABLE_ALREADY_EXISTS,
                "table_already_exists",
                info.name.clone(),
            )
            .into());
        }
        if !spacestorage_query::columnar_ir::is_virtual_engine(&existing.engine)
            || !existing.engine.eq_ignore_ascii_case(&info.engine)
        {
            return Err(ColumnarError::not_implemented(
                "create_or_replace",
                format!(
                    "CREATE OR REPLACE of {} {} over an existing {} is not implemented",
                    info.engine, info.name, existing.engine
                ),
            )
            .into());
        }
    }
    if cancel.is_cancelled() {
        return Err(ExecError::Cancelled);
    }

    let mut descriptor = info.clone();
    descriptor.namespace = plan.namespace.clone();
    descriptor.database = database.clone();
    descriptor.source = spacestorage_query::columnar_ir::TableSource::User {
        database: database.clone(),
        table: descriptor.name.clone(),
    };
    match &existing {
        Some(existing) => {
            // `CREATE OR REPLACE` keeps the durable identity and appends a new
            // descriptor; recovery keeps the last `CreateTable` for the id.
            descriptor.table_id = existing.table_id;
            descriptor.schema_version = existing.schema_version.saturating_add(1);
        }
        None => {
            descriptor.table_id = uuid::Uuid::now_v7();
            descriptor.schema_version = 1;
        }
    }

    engine.append_create(&descriptor).await?;
    let tag = if descriptor.engine.eq_ignore_ascii_case(
        spacestorage_query::columnar_ir::MATERIALIZED_VIEW_ENGINE,
    ) {
        "materialized_view"
    } else {
        "view"
    };
    if existing.is_some() {
        engine.catalog().restore(&plan.namespace, descriptor);
    } else if !engine.catalog().create(&plan.namespace, descriptor.clone())? {
        if if_not_exists {
            return Ok(done("create"));
        }
        return Err(ColumnarError::refused(
            TABLE_ALREADY_EXISTS,
            "table_already_exists",
            descriptor.name,
        )
        .into());
    }
    Ok(done(tag))
}


/// `CREATE INDEX … ON t (column) TYPE … GRANULARITY n` (`025` W5 `T199`,
/// `FR-CH-083`). The declared type is parsed first: a type the read path does
/// not consult is a `48` naming it, never a stored-and-ignored index. The
/// declaration is then durable, and every live part gets its sidecar built on
/// the blocking pool under one admission token (`FR-CH-238/241`).
#[allow(clippy::too_many_arguments)]
async fn create_index(
    engine: &ColumnarEngine,
    plan: &RelationalPlan,
    database: Option<&str>,
    table: &str,
    name: &str,
    column: u16,
    index_type: &str,
    granularity: u32,
    if_not_exists: bool,
    cancel: &CancelToken,
) -> Result<ColumnarResult, ExecError> {
    let existing = engine
        .catalog()
        .lookup(&plan.namespace, database, table)?;
    if spacestorage_query::columnar_ir::is_virtual_engine(&existing.engine)
        || spacestorage_query::columnar_ir::is_dictionary_engine(&existing.engine)
    {
        return Err(ColumnarError::not_implemented(
            "create_index",
            format!(
                "CREATE INDEX is not supported for {} {}",
                existing.engine, existing.name
            ),
        )
        .into());
    }
    let column_def = existing
        .columns
        .iter()
        .find(|candidate| candidate.ordinal == column)
        .cloned()
        .ok_or_else(|| {
            ColumnarError::bad_argument(
                "index_column",
                format!("column ordinal {column} is not in table {}", existing.name),
            )
        })?;
    let name_key = name.to_ascii_lowercase();
    if existing
        .skip_indexes()
        .iter()
        .any(|(declared, _)| declared.eq_ignore_ascii_case(&name_key))
    {
        if if_not_exists {
            return Ok(done("create_index"));
        }
        return Err(ColumnarError::refused(
            TABLE_ALREADY_EXISTS,
            "index_already_exists",
            name.to_string(),
        )
        .into());
    }

    // Parse before any state changes: an unconsulted type is refused by name.
    let kind = crate::index::skip::SkipKind::parse(index_type)?;
    // Token and n-gram indexes are built from the text of a value; declaring one
    // on a non-string column would build an empty filter that proves every probe
    // absent. Refuse instead of storing an index that can hide rows.
    if matches!(
        kind,
        crate::index::skip::SkipKind::TokenBf { .. }
            | crate::index::skip::SkipKind::NgramBf { .. }
    ) && !matches!(
        column_def.domain,
        spacestorage_types::ValueDomain::Utf8 | spacestorage_types::ValueDomain::Bytes
    ) {
        return Err(ColumnarError::not_implemented(
            "index_column",
            format!(
                "index {} type {} indexes only String columns, but {} is {}",
                name,
                kind.sql(),
                column_def.name,
                spacestorage_query::columnar_ir::clickhouse_type_name(column_def.domain.clone())
            ),
        )
        .into());
    }
    let spec = crate::index::skip::SkipIndexSpec {
        name: name_key.clone(),
        column,
        kind,
        granularity,
    };
    if cancel.is_cancelled() {
        return Err(ExecError::Cancelled);
    }

    // Declare the index durably first. A concurrent INSERT after this point
    // builds the sidecar from the same declaration; a part written before it is
    // covered by the build below, and any part still missing data just falls
    // back to the min/max summary.
    let mut descriptor = existing.clone();
    descriptor.set_skip_index(&name_key, &spec.definition());
    engine.append_create(&descriptor).await?;
    engine.catalog().restore(&plan.namespace, descriptor);

    let runtime = engine.runtime(&existing).await?;
    let manifest = runtime.manifest.pin();
    let dir = runtime.dir.clone();
    let domain = column_def.domain.clone();
    let memory: u64 = manifest.parts.iter().map(|part| part.bytes).sum();
    let _token = engine.admission().try_acquire(&plan.namespace, memory)?;

    let seam = engine.seam_log().clone();
    let cipher = engine.cipher_for(&existing);
    spacestorage_storage::blocking::offload(&seam, "columnar_index_build", move || {
        for part in &manifest.parts {
            let path = dir.join(&part.part_name);
            let Ok(entries) =
                crate::index::skip::build_for_part(&path, &spec, &domain, cipher.as_ref())
            else {
                // A part that vanished or cannot be read contributes no entry;
                // the prune falls back instead of trusting a fabricated one.
                continue;
            };
            // Preserve every other declared index's entries in the sidecar.
            let mut all = match crate::index::skip::read_sidecar_with(&path, cipher.as_deref()) {
                Some(Ok(entries)) => entries
                    .into_iter()
                    .filter(|entry| entry.index != spec.name)
                    .collect::<Vec<_>>(),
                _ => Vec::new(),
            };
            all.extend(entries);
            let _ = crate::index::skip::write_sidecar_with_cipher(
                &path,
                &all,
                cipher
                    .as_ref()
                    .map(|cipher| (cipher.as_ref(), existing.table_id)),
            );
        }
    })
    .await
    .map_err(|error| ColumnarError::Storage(error.to_string()))?;

    Ok(done("create_index"))
}

/// `CREATE DICTIONARY …` (`025` W5 `T195`, `FR-CH-159/160/161`). The binder
/// validated source, layout, key, attributes and types and stored the
/// definition on the descriptor. This function owns the durable path: one
/// `CCP1 CreateTable`, then one catalog entry, a directory + runtime, and the
/// first real load. A load failure is reported and leaves the dictionary with a
/// failed status; it is never served as an empty or stale snapshot.
async fn create_dictionary(
    engine: &ColumnarEngine,
    plan: &RelationalPlan,
    info: &ColumnarTableInfo,
    if_not_exists: bool,
    cancel: &CancelToken,
) -> Result<ColumnarResult, ExecError> {
    if !spacestorage_query::columnar_ir::is_dictionary_engine(&info.engine) {
        return Err(ColumnarError::not_implemented(
            "create_dictionary",
            format!("{} is not a dictionary", info.name),
        )
        .into());
    }
    let Some(definition) = info.dictionary_definition() else {
        return Err(ColumnarError::not_implemented(
            "dictionary_definition",
            format!("dictionary {} has no stored definition", info.name),
        )
        .into());
    };
    let declared = std::iter::once(definition.primary_key.as_str())
        .chain(definition.attributes.iter().map(|attribute| attribute.name.as_str()))
        .collect::<Vec<_>>();
    if declared.len() != info.columns.len()
        || info
            .columns
            .iter()
            .zip(&declared)
            .any(|(column, expected)| !column.name.eq_ignore_ascii_case(expected))
    {
        return Err(ColumnarError::bad_argument(
            "dictionary_columns",
            format!(
                "dictionary {} descriptor columns do not match the declared key/attributes",
                info.name
            ),
        )
        .into());
    }
    let database = if info.database.is_empty() {
        plan.database.clone().unwrap_or_else(|| "default".into())
    } else {
        info.database.clone()
    };
    if engine
        .catalog()
        .contains(&plan.namespace, Some(&database), &info.name)
    {
        if if_not_exists {
            return Ok(done("create"));
        }
        return Err(ColumnarError::refused(
            TABLE_ALREADY_EXISTS,
            "table_already_exists",
            info.name.clone(),
        )
        .into());
    }
    if cancel.is_cancelled() {
        return Err(ExecError::Cancelled);
    }

    let mut descriptor = info.clone();
    descriptor.namespace = plan.namespace.clone();
    descriptor.database = database.clone();
    descriptor.schema_version = 1;
    descriptor.table_id = uuid::Uuid::now_v7();
    descriptor.source = spacestorage_query::columnar_ir::TableSource::User {
        database: database.clone(),
        table: descriptor.name.clone(),
    };

    engine.append_create(&descriptor).await?;
    if !engine
        .catalog()
        .create(&plan.namespace, descriptor.clone())?
    {
        if if_not_exists {
            return Ok(done("create"));
        }
        return Err(ColumnarError::refused(
            TABLE_ALREADY_EXISTS,
            "table_already_exists",
            descriptor.name.clone(),
        )
        .into());
    }
    let table_dir = engine.table_dir(descriptor.table_id);
    spacestorage_storage::blocking::offload(engine.seam_log(), "columnar_ddl_dir", move || {
        std::fs::create_dir_all(&table_dir)
    })
    .await
    .map_err(|error| ColumnarError::Storage(error.to_string()))?
    .map_err(ColumnarError::from)?;
    engine.runtime(&descriptor).await?;
    engine
        .refresh_dictionary(&plan.namespace, Some(&database), &descriptor.name)
        .await?;
    Ok(done("dictionary"))
}

/// `SYSTEM RELOAD DICTIONARY db.name` (`FR-CH-159/163`): the documented
/// invalidate/refresh trigger runs the same durable path the scheduler uses and
/// refuses a non-dictionary by name.
async fn reload_dictionary(
    engine: &ColumnarEngine,
    plan: &RelationalPlan,
    database: Option<&str>,
    table: &str,
    cancel: &CancelToken,
) -> Result<ColumnarResult, ExecError> {
    if cancel.is_cancelled() {
        return Err(ExecError::Cancelled);
    }
    let info = engine.catalog().lookup(&plan.namespace, database, table)?;
    if !spacestorage_query::columnar_ir::is_dictionary_engine(&info.engine) {
        return Err(ColumnarError::not_implemented(
            "reload_dictionary",
            format!("{} is not a dictionary", info.name),
        )
        .into());
    }
    engine
        .refresh_dictionary(&plan.namespace, Some(&info.database), &info.name)
        .await?;
    Ok(done("reload_dictionary"))
}

/// columns in the same ordinals, or the buffer could never flush a row.
fn validate_buffer_target(
    engine: &ColumnarEngine,
    plan: &RelationalPlan,
    info: &ColumnarTableInfo,
    database: &str,
) -> Result<(), ColumnarError> {
    let args = info.engine_args();
    if args.len() < 2 || args[1].trim().is_empty() {
        return Err(ColumnarError::bad_argument(
            "engine_args",
            "Buffer requires a target table",
        ));
    }
    let target_database = if args[0].trim().is_empty() {
        database.to_string()
    } else {
        args[0].clone()
    };
    let target = engine
        .catalog()
        .lookup(&plan.namespace, Some(&target_database), &args[1])?;
    if target.columns.len() != info.columns.len()
        || target.columns.iter().zip(&info.columns).any(|(left, right)| {
            left.ordinal != right.ordinal
                || left.name != right.name
                || left.domain != right.domain
        })
    {
        return Err(ColumnarError::type_mismatch(
            "buffer_target",
            format!("buffer structure differs from target {}.{}", target_database, args[1]),
        ));
    }
    Ok(())
}

async fn drop_table(
    engine: &ColumnarEngine,
    plan: &RelationalPlan,
    database: Option<&str>,
    table: &str,
    if_exists: bool,
    cancel: &CancelToken,
) -> Result<ColumnarResult, ExecError> {
    let existing = match engine.catalog().lookup(&plan.namespace, database, table) {
        Ok(info) => Some(info),
        Err(error) if error.code() == 60 && if_exists => None,
        Err(error) => return Err(error.into()),
    };
    let Some(existing) = existing else {
        return Ok(done("drop"));
    };
    if cancel.is_cancelled() {
        return Err(ExecError::Cancelled);
    }
    // `025` W5 `T201`: a live materialized view or dictionary sources this
    // table; dropping it would leave that dependent pointing at nothing. Refuse
    // by name instead of silently breaking the dependent.
    engine.refuse_if_depended_on(&plan.namespace, &existing.database, &existing.name)?;

    engine
        .append_drop(existing.table_id, existing.schema_version)
        .await?;
    engine.catalog().drop_table(
        &plan.namespace,
        Some(&existing.database),
        &existing.name,
    );
    engine.remove_runtime(existing.table_id);
    if spacestorage_query::columnar_ir::is_virtual_engine(&existing.engine) {
        // A view owns no directory; the durable descriptor tombstone is all it
        // has.
        return Ok(done("drop"));
    }
    // Best effort: the tombstone, not the unlink, is what makes replay ignore it.
    // T243: the directory removal is blocking IO; the seam owns it.
    let dir = engine.table_dir(existing.table_id);
    let _ = spacestorage_storage::blocking::offload(
        engine.seam_log(),
        "columnar_ddl_dir",
        move || {
            let _ = std::fs::remove_dir_all(&dir);
        },
    )
    .await;
    Ok(done("drop"))
}

/// A column type the storage codec can encode: a W1 scalar leaf, optionally
/// under `Nullable`/`LowCardinality` wrappers and `Array`/`Tuple`/`Map`
/// composites (`T166`). The nesting bound is the type tree's declared maximum.
fn is_supported_column_domain(domain: &spacestorage_types::ValueDomain) -> bool {
    use spacestorage_types::ValueDomain;
    if domain.composite_depth() > spacestorage_types::MAX_COMPOSITE_TYPE_DEPTH {
        return false;
    }
    match domain {
        ValueDomain::Nullable { inner } | ValueDomain::LowCardinality { inner, .. } => {
            is_supported_column_domain(inner)
        }
        ValueDomain::Array { inner, .. } => is_supported_column_domain(inner),
        ValueDomain::Tuple { fields, .. } => {
            fields.iter().all(is_supported_column_domain)
        }
        ValueDomain::Map { key, value, .. } => {
            is_supported_column_domain(key) && is_supported_column_domain(value)
        }
        ValueDomain::Json { typed_paths, .. } => {
            typed_paths.iter().all(|(_, domain)| is_supported_column_domain(domain))
        }
        ValueDomain::Variant { types, .. } => {
            !types.is_empty() && types.iter().all(is_supported_column_domain)
        }
        ValueDomain::Dynamic { max_types } => *max_types > 0,
        ValueDomain::AggregateFunction { args, .. } => {
            args.iter().all(is_supported_column_domain)
        }
        ValueDomain::SimpleAggregateFunction { arg, .. } => is_supported_column_domain(arg),
        other => is_w1_domain(other.clone()),
    }
}

/// Refuse a descriptor the engine cannot honor, before anything is durable.
pub fn validate_create(info: &ColumnarTableInfo) -> Result<(), ColumnarError> {
    let engine = info.engine.to_ascii_lowercase();
    let base_engine =
        spacestorage_query::distributed::base_engine_name(&info.engine).to_ascii_lowercase();
    let sort_engine = matches!(
        base_engine.as_str(),
        "mergetree"
            | "replacingmergetree"
            | "summingmergetree"
            | "collapsingmergetree"
            | "versionedcollapsingmergetree"
            | "aggregatingmergetree"
            | "graphitemergetree"
    );
    let log_engine = matches!(engine.as_str(), "log" | "tinylog" | "stripelog");
    let null_engine = engine == "null";
    let mem_engine = matches!(engine.as_str(), "memory" | "set" | "join" | "buffer");
    // `025` W4: a `Distributed` table owns no local parts; it is a coordinator
    // view over shard tables (`FR-CH-101/125`). It still declares and renders its
    // own column list, exactly like ClickHouse.
    let distributed_engine = engine == "distributed";
    if !(sort_engine || log_engine || null_engine || mem_engine || distributed_engine) {
        return Err(ColumnarError::not_implemented(
            "create_engine",
            format!("engine {} is not implemented", info.engine),
        ));
    }
    if base_engine == "graphitemergetree" {
        let args = spacestorage_query::distributed::base_engine_args(
            &info.engine,
            &info.engine_args(),
        );
        if args.first().map(|arg| arg.trim().is_empty()).unwrap_or(true) {
            return Err(ColumnarError::bad_argument(
                "engine_args",
                "GraphiteMergeTree requires a config section name",
            ));
        }
        if !info.columns.iter().any(|column| {
            matches!(
                column.domain,
                spacestorage_types::ValueDomain::DateTime
                    | spacestorage_types::ValueDomain::Date
            )
        }) {
            return Err(ColumnarError::type_mismatch(
                "graphite",
                "GraphiteMergeTree requires a DateTime column",
            ));
        }
    }
    if info.columns.is_empty() {
        return Err(ColumnarError::bad_argument(
            "create_columns",
            "a table needs at least one column",
        ));
    }
    for column in &info.columns {
        // `Nullable(T)` / `LowCardinality(T)` wrap one of the 13 W1 storage
        // domains (`025` T164/T165); `Array`/`Tuple`/`Map`/`Nested` extend the
        // same tree (`T166`). Every leaf must have a plain codec and the
        // declared nesting bound is enforced here as well as in the parser.
        if !is_supported_column_domain(&column.domain) {
            if column.domain.composite_depth() > spacestorage_types::MAX_COMPOSITE_TYPE_DEPTH {
                return Err(ColumnarError::bad_argument(
                    "create_column_type",
                    format!(
                        "{} nests deeper than the declared maximum of {} composite levels",
                        column.domain.report_name(),
                        spacestorage_types::MAX_COMPOSITE_TYPE_DEPTH
                    ),
                ));
            }
            return Err(ColumnarError::not_implemented(
                "create_column_type",
                format!("{} is not a W1 type", column.domain.report_name()),
            ));
        }
        if matches!(column.domain, spacestorage_types::ValueDomain::FixedString { len } if len == 0)
        {
            return Err(ColumnarError::bad_argument(
                "fixedstring_length",
                "FixedString length must be at least 1",
            ));
        }
        if *column.domain.base_domain() == spacestorage_types::ValueDomain::Float64
            && (info.order_by.contains(&column.name) || info.primary_key.contains(&column.name))
        {
            return Err(ColumnarError::bad_argument(
                "order_by",
                format!("Float64 column {} cannot be a key", column.name),
            ));
        }
    }
    if sort_engine {
        if info.order_by.is_empty() {
            return Err(ColumnarError::bad_argument(
                "order_by",
                "ORDER BY must name at least one column",
            ));
        }
        for name in info.order_by.iter().chain(info.primary_key.iter()) {
            if !info.columns.iter().any(|column| &column.name == name) {
                return Err(ColumnarError::bad_argument(
                    "order_by",
                    format!("unknown column {name}"),
                ));
            }
        }
        if !info.primary_key.is_empty() {
            let prefix = info.order_by.iter().take(info.primary_key.len());
            if prefix.zip(&info.primary_key).any(|(left, right)| left != right) {
                return Err(ColumnarError::bad_argument(
                    "primary_key",
                    "PRIMARY KEY must be a prefix of ORDER BY",
                ));
            }
        }
    } else if !info.order_by.is_empty() || !info.primary_key.is_empty() {
        return Err(ColumnarError::bad_argument(
            "order_by",
            format!("engine {} has no sort key", info.engine),
        ));
    }
    if !(1..=1_048_576).contains(&info.index_granularity) {
        return Err(ColumnarError::bad_argument(
            "index_granularity",
            format!("{} is out of range", info.index_granularity),
        ));
    }
    if !sort_engine && !matches!(info.partition_by, PartitionSpec::None) {
        return Err(ColumnarError::bad_argument(
            "partition_by",
            format!("engine {} has no PARTITION BY", info.engine),
        ));
    }
    if !sort_engine && info.sample_by.is_some() {
        return Err(ColumnarError::bad_argument(
            "sample_by",
            format!("engine {} has no SAMPLE BY", info.engine),
        ));
    }
    let partition_column = match &info.partition_by {
        PartitionSpec::None => None,
        PartitionSpec::ToYYYYMM { column }
        | PartitionSpec::ToYYYYMMDD { column }
        | PartitionSpec::Column { column } => Some(column),
    };
    if let Some(name) = partition_column {
        let column = info
            .columns
            .iter()
            .find(|column| &column.name == name)
            .ok_or_else(|| {
                ColumnarError::bad_argument("partition_by", format!("unknown column {name}"))
            })?;
        if !matches!(
            column.domain,
            spacestorage_types::ValueDomain::Date | spacestorage_types::ValueDomain::DateTime
        ) {
            return Err(ColumnarError::type_mismatch(
                "partition_by",
                format!(
                    "column {name} is {} but must be Date or DateTime",
                    column.domain.report_name()
                ),
            ));
        }
    }
    Ok(())
}

pub(crate) fn render_create(info: &ColumnarTableInfo) -> String {
    let columns = info
        .columns
        .iter()
        .map(|column| {
            let codec = match column.codec.as_deref().filter(|codec| !codec.is_empty()) {
                Some(_) => format!(" {}", column.codec_chain().sql()),
                None => String::new(),
            };
            format!(
                "{} {}{}",
                column.name,
                crate::plain::clickhouse_type_name(column.domain.clone()),
                codec
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let args = info.engine_args();
    let engine = if args.is_empty() {
        info.engine.clone()
    } else {
        format!("{}({})", info.engine, args.join(", "))
    };
    let order = if info.order_by.is_empty() {
        String::new()
    } else {
        format!(" ORDER BY ({})", info.order_by.join(", "))
    };
    let partition = match &info.partition_by {
        PartitionSpec::None => String::new(),
        PartitionSpec::ToYYYYMM { column } => format!(" PARTITION BY toYYYYMM({column})"),
        PartitionSpec::ToYYYYMMDD { column } => format!(" PARTITION BY toYYYYMMDD({column})"),
        PartitionSpec::Column { column } => format!(" PARTITION BY {column}"),
    };
    let sample = match &info.sample_by {
        Some(column) => format!(" SAMPLE BY {column}"),
        None => String::new(),
    };
    let ttl = render_ttl(&info.ttl_clauses());
    format!(
        "CREATE TABLE {} ({columns}) ENGINE = {engine}{partition}{order}{sample}{ttl}",
        info.name
    )
}

fn render_ttl(clauses: &[spacestorage_query::columnar_ir::TtlClause]) -> String {
    if clauses.is_empty() {
        return String::new();
    }
    let rendered = clauses
        .iter()
        .map(|clause| {
            let action = match &clause.action {
                spacestorage_query::columnar_ir::TtlAction::Delete => "DELETE".to_string(),
                spacestorage_query::columnar_ir::TtlAction::Recompress { codec } => {
                    format!("RECOMPRESS CODEC('{codec}')")
                }
                spacestorage_query::columnar_ir::TtlAction::MoveToVolume { volume } => {
                    format!("TO VOLUME '{volume}'")
                }
                spacestorage_query::columnar_ir::TtlAction::MoveToDisk { disk } => {
                    format!("TO DISK '{disk}'")
                }
            };
            format!(
                "{} + INTERVAL {} SECOND {action}",
                clause.column, clause.interval_seconds
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!(" TTL {rendered}")
}

fn done(tag: &str) -> ColumnarResult {
    ColumnarResult {
        schema: Vec::new(),
        batches: Vec::new(),
        tag: tag.into(),
        rows: 0,
        counters: Default::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_types::ValueDomain;
    use std::collections::BTreeMap;

    fn info(engine: &str) -> ColumnarTableInfo {
        ColumnarTableInfo {
            table_id: uuid::Uuid::nil(),
            namespace: "n".into(),
            database: "default".into(),
            name: "t".into(),
            engine: engine.into(),
            columns: vec![spacestorage_query::columnar_ir::ColumnDef {
                name: "id".into(),
                ordinal: 0,
                domain: ValueDomain::Uint64,
                nullable: false,
                default: None,
                comment: None,
                codec: None,
            }],
            order_by: vec!["id".into()],
            primary_key: vec![],
            partition_by: PartitionSpec::None,
            schema_version: 1,
            index_granularity: 8192,
            settings: BTreeMap::new(),
            create_query: String::new(),
            sample_by: None,
            source: spacestorage_query::columnar_ir::TableSource::User {
                database: "default".into(),
                table: "t".into(),
            },
        }
    }

    /// T157: an engine with no built implementation is refused by name, never
    /// silently aliased to `MergeTree`; the engines this wave builds are accepted.
    #[test]
    fn unsupported_engine_is_refused_by_name_48() {
        let error = validate_create(&info("Kafka")).unwrap_err();
        assert_eq!(error.code(), 48);
        assert!(format!("{error}").contains("Kafka"), "{error}");
        // `025` W4 (`T183`): the `Replicated*` family is built; the group is
        // registered by `create`, so the shape check accepts it.
        assert!(validate_create(&info("ReplicatedMergeTree")).is_ok());
        assert!(validate_create(&info("AggregatingMergeTree")).is_ok());
        let mut mem = info("Memory");
        mem.order_by.clear();
        assert!(validate_create(&mem).is_ok());
        let mut log = info("Log");
        log.order_by.clear();
        assert!(validate_create(&log).is_ok());
    }

    /// T157: the log family owns no sort key.
    #[test]
    fn log_engine_refuses_an_order_by_key() {
        let error = validate_create(&info("Log")).unwrap_err();
        assert_eq!(error.code(), 36, "{error}");
    }

    /// T096: a primary key that is not an ORDER BY prefix is `36`.
    #[test]
    fn primary_key_not_a_prefix_is_36() {
        let mut info = info("MergeTree");
        info.columns.push(spacestorage_query::columnar_ir::ColumnDef {
            name: "other".into(),
            ordinal: 1,
            domain: ValueDomain::Uint64,
            nullable: false,
            default: None,
            comment: None,
            codec: None,
        });
        info.primary_key = vec!["other".into()];
        let error = validate_create(&info).unwrap_err();
        assert_eq!(error.code(), 36);
        assert!(format!("{error}").contains("prefix"), "{error}");
    }

    /// T096: a FixedString(0) column is refused, never silently widened.
    #[test]
    fn fixedstring_zero_is_refused() {
        let mut info = info("MergeTree");
        info.columns[0].domain = ValueDomain::FixedString { len: 0 };
        let error = validate_create(&info).unwrap_err();
        assert_eq!(error.code(), 36);
    }
}
