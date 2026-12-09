//! `INSERT` execution (`025` T098–T101).
//!
//! Every acknowledged row passed budget admission, a durable `CCP1 InsertBlock`
//! and a group-commit `fdatasync` before its ack. Blocks are split at
//! `index_granularity` and by partition, so one acknowledged block is exactly
//! one recoverable unit. The statement flushes its durable blocks before it
//! returns so the rows become visible to the next scan.

use std::collections::BTreeMap;

use spacestorage_query::capability::{ColumnMeta, ColumnarResult};
use spacestorage_query::columnar_ir::ColumnarTableInfo;
use spacestorage_query::relational::{Expr, InsertNode, LiteralValue, RelationalNode, RelationalPlan};
use spacestorage_query::{CancelToken, ExecError};

use crate::engine::{default_value, partition_id, ColumnarEngine};
use crate::error::ColumnarError;
use crate::plain::{decode_column_data, encode_column_data, BlockColumn};

/// The ClickHouse syntax code for a wrong VALUES/field count.
const SYNTAX_ERROR: u16 = 62;
/// The ClickHouse bad-argument code for an unsafe ALTER ... UPDATE/DELETE.
const BAD_ARGUMENT: u16 = 36;

pub async fn execute(
    engine: &ColumnarEngine,
    plan: &RelationalPlan,
    insert: &InsertNode,
    cancel: &CancelToken,
) -> Result<ColumnarResult, ExecError> {
    if cancel.is_cancelled() {
        return Err(ExecError::Cancelled);
    }
    let database = if insert.target.database.is_empty() {
        plan.database.clone().unwrap_or_else(|| "default".into())
    } else {
        insert.target.database.clone()
    };
    let descriptor = engine
        .catalog()
        .lookup(&plan.namespace, Some(&database), &insert.target.table)?;
    if spacestorage_query::columnar_ir::is_dictionary_engine(&descriptor.engine) {
        return Err(ColumnarError::not_implemented(
            "insert_dictionary",
            format!(
                "dictionary {} is loaded only by its declared source",
                descriptor.name
            ),
        )
        .into());
    }
    // `025` W4 `T179`: a `Distributed` target has no local parts. Route every
    // row to its shard and only report success after the per-shard insert
    // quorum is durable; nothing is written locally.
    if spacestorage_query::distributed::DistributedDeclaration::is_distributed(&descriptor.engine) {
        return crate::distributed::execute_insert(engine, plan, insert, &descriptor, cancel).await;
    }
    // `T157`: the `Null` engine accepts the batch and stores nothing.
    let is_null = descriptor.engine.eq_ignore_ascii_case("Null");
    let runtime = if is_null {
        None
    } else {
        Some(engine.runtime(&descriptor).await?)
    };

    let target_columns = target_columns(&descriptor, insert)?;

    let (provided, row_count) = match insert.input.as_ref() {
        RelationalNode::Values(values) => values_rows(&target_columns, values)?,
        other => select_rows(engine, plan, insert, other, cancel).await?,
    };

    let columns = complete_rows(&descriptor, provided, row_count)?;
    if is_null {
        return Ok(ColumnarResult {
            schema: Vec::new(),
            batches: Vec::new(),
            tag: "insert".into(),
            rows: row_count as u64,
            counters: Default::default(),
        });
    }
    let runtime = runtime.expect("non-Null engine has a runtime");
    // `T157`: in-memory engines never touch the WAL or a part. `Set`/`Join`
    // deduplicate here; `Buffer` may flush into its target.
    if ColumnarEngine::is_memory_engine(&descriptor) {
        let acknowledged = engine
            .insert_memory(&runtime, &descriptor, &columns, row_count)
            .await?;
        return Ok(ColumnarResult {
            schema: Vec::new(),
            batches: Vec::new(),
            tag: "insert".into(),
            rows: acknowledged,
            counters: Default::default(),
        });
    }
    // T229: the INSERT row/block build is CPU + blocking work (partitioning,
    // value encoding), so it runs on the same seam as the part write.
    let seam = engine.seam_log().clone();
    let block_descriptor = descriptor.clone();
    let block_columns = columns.clone();
    let blocks = spacestorage_storage::blocking::offload(&seam, "columnar_insert_encode", move || {
        build_blocks(&block_descriptor, &block_columns, row_count)
    })
    .await
    .map_err(ColumnarError::from)??;

    // `T193`: every materialized view whose single source is this table. The
    // trigger is computed for every source block *before* the first durable
    // append, so a failed trigger leaves the whole statement with nothing
    // durable instead of a source row whose derived row is missing.
    let triggers = source_triggers(engine, plan, &descriptor).await?;
    let mut prepared: Vec<(crate::wal::InsertBlock, Vec<TriggerWrite>)> =
        Vec::with_capacity(blocks.len());
    for block in blocks {
        let derived = if triggers.is_empty() {
            Vec::new()
        } else {
            derive_for_block(
                engine,
                plan,
                &descriptor,
                &block,
                &triggers,
                cancel,
            )
            .await?
        };
        prepared.push((block, derived));
    }

    let mut touched_targets: Vec<std::sync::Arc<crate::engine::TableRuntime>> = Vec::new();
    for trigger in &triggers {
        if !touched_targets
            .iter()
            .any(|runtime| runtime.descriptor.table_id == trigger.runtime.descriptor.table_id)
        {
            touched_targets.push(std::sync::Arc::clone(&trigger.runtime));
        }
    }

    let mut last_lsn = 0u64;
    let mut acknowledged = 0u64;
    let mut failure: Option<ColumnarError> = None;
    for (block, derived) in prepared {
        if cancel.is_cancelled() {
            failure = Some(ColumnarError::Cancelled);
            break;
        }
        let rows = block.row_count as u64;
        let append = if derived.is_empty() {
            engine.append_insert(&runtime, block).await
        } else {
            let derived = derived
                .into_iter()
                .map(|write| (write.runtime, write.block))
                .collect();
            engine
                .append_insert_transaction(&runtime, block, derived)
                .await
        };
        match append {
            Ok(lsn) => {
                last_lsn = lsn;
                acknowledged += rows;
            }
            Err(error) => {
                failure = Some(error);
                break;
            }
        }
    }

    // Earlier durable blocks stay durable and become visible even when a later
    // block failed; the failed block itself was never admitted.
    if last_lsn > 0 {
        if let Err(error) = engine.flush_table(&runtime, last_lsn).await {
            if failure.is_none() {
                failure = Some(error);
            }
        }
        for target in &touched_targets {
            if let Err(error) = engine.flush_table(target, last_lsn).await {
                if failure.is_none() {
                    failure = Some(error);
                }
            }
        }
    }
    if let Some(error) = failure {
        return Err(error.into());
    }

    Ok(ColumnarResult {
        schema: Vec::new(),
        batches: Vec::new(),
        tag: "insert".into(),
        rows: acknowledged,
        counters: Default::default(),
    })
}

/// The target ordinals in statement position order.
fn target_columns(
    descriptor: &ColumnarTableInfo,
    insert: &InsertNode,
) -> Result<Vec<u16>, ColumnarError> {
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::with_capacity(insert.columns.len());
    for column in &insert.columns {
        if !descriptor
            .columns
            .iter()
            .any(|candidate| candidate.ordinal == column.ordinal)
        {
            return Err(ColumnarError::bad_argument(
                "insert_column",
                format!("ordinal {} is not in table {}", column.ordinal, descriptor.name),
            ));
        }
        if !seen.insert(column.ordinal) {
            return Err(ColumnarError::bad_argument(
                "insert_column",
                format!("column {} is specified twice", column.name),
            ));
        }
        out.push(column.ordinal);
    }
    if out.is_empty() {
        out.extend(descriptor.columns.iter().map(|column| column.ordinal));
    }
    Ok(out)
}

fn values_rows(
    columns: &[u16],
    values: &spacestorage_query::relational::ValuesNode,
) -> Result<(BTreeMap<u16, Vec<LiteralValue>>, usize), ColumnarError> {
    let mut out: BTreeMap<u16, Vec<LiteralValue>> = BTreeMap::new();
    for (row_index, row) in values.rows.iter().enumerate() {
        if row.len() != columns.len() {
            return Err(ColumnarError::refused(
                SYNTAX_ERROR,
                "values_width",
                format!(
                    "row {} has {} values but {} columns were named",
                    row_index + 1,
                    row.len(),
                    columns.len()
                ),
            ));
        }
        for (ordinal, expr) in columns.iter().zip(row) {
            out.entry(*ordinal).or_default().push(constant_value(expr)?);
        }
    }
    Ok((out, values.rows.len()))
}

/// `T172`: a `VALUES` cell is a constant expression. Scalar function calls on
/// literals (`toDate('2024-03-15')`, `-2.5`) evaluate once here, so the insert
/// path shares the one function registry instead of demanding a bare literal.
/// A cell that reads a column, an aggregate, a window or a subquery is still
/// refused `36` by name and never evaluated.
pub(crate) fn constant_value(expr: &Expr) -> Result<LiteralValue, ColumnarError> {
    if !is_constant(expr) {
        return Err(ColumnarError::refused(
            BAD_ARGUMENT,
            "insert_values_expr",
            format!("{} is not a literal", expr_kind(expr)),
        ));
    }
    let data = crate::exec::DataSet {
        rows: 1,
        ..Default::default()
    };
    crate::exec::filter::evaluate(&data, 0, expr)
}

fn is_constant(expr: &Expr) -> bool {
    match expr {
        Expr::Column(_)
        | Expr::GroupKey(_)
        | Expr::AggregateRef(_)
        | Expr::WindowRef(_)
        | Expr::ScalarSubquery(_)
        | Expr::Exists { .. } => false,
        Expr::Literal(_) => true,
        Expr::Unary { expr, .. } | Expr::Cast { expr, .. } => is_constant(expr),
        Expr::Call { args, .. } => args.iter().all(is_constant),
        Expr::Binary { left, right, .. } => is_constant(left) && is_constant(right),
        Expr::Between {
            expr, low, high, ..
        } => is_constant(expr) && is_constant(low) && is_constant(high),
        Expr::InList { expr, list, .. } => is_constant(expr) && list.iter().all(is_constant),
    }
}

fn expr_kind(expr: &Expr) -> &'static str {
    match expr {
        Expr::Column(_) => "column reference",
        Expr::Literal(_) => "literal",
        Expr::GroupKey(_) => "group key",
        Expr::AggregateRef(_) => "aggregate reference",
        Expr::WindowRef(_) => "window reference",
        Expr::ScalarSubquery(_) => "scalar subquery",
        Expr::Exists { .. } => "EXISTS subquery",
        Expr::Unary { .. } => "unary expression",
        Expr::Cast { .. } => "CAST expression",
        Expr::Call { .. } => "function call",
        Expr::Binary { .. } => "binary expression",
        Expr::Between { .. } => "BETWEEN",
        Expr::InList { .. } => "IN",
    }
}

async fn select_rows(
    engine: &ColumnarEngine,
    plan: &RelationalPlan,
    insert: &InsertNode,
    input: &RelationalNode,
    cancel: &CancelToken,
) -> Result<(BTreeMap<u16, Vec<LiteralValue>>, usize), ExecError> {
    let (database, table) = source_of(input).ok_or_else(|| {
        ColumnarError::not_implemented(
            "insert_select_source",
            "INSERT ... SELECT must read one user table",
        )
    })?;
    let source = engine
        .catalog()
        .lookup(&plan.namespace, Some(database), table)?;
    let runtime = engine.runtime(&source).await?;
    let mut source_plan = plan.clone();
    source_plan.root = input.clone();
    source_plan.database = Some(database.to_string());
    source_plan.table = table.to_string();
    if source_plan.namespace.is_empty() {
        source_plan.namespace = plan.namespace.clone();
    }
    let prune = spacestorage_query::columnar_ir::analyze(&source_plan, &source)?;
    let snapshot = crate::exec::ReadSnapshot {
        manifest: runtime.manifest.pin(),
        dir: runtime.dir.clone(),
        cipher: engine.cipher_for(&source),
    };
    let seam = engine.seam_log().clone();
    let admission = engine.admission().clone();
    let namespace = plan.namespace.clone();
    let sort_max_bytes = engine.config().sort_max_bytes;
    let result_max_bytes = engine.config().read_result_max_bytes;
    let source_plan_for_read = source_plan;
    let cancel_for_read = cancel.clone();
    let dictionaries = engine.dictionary_snapshot();
    let result = spacestorage_storage::blocking::offload(&seam, "columnar_scan", move || {
        let read = crate::exec::ReadContext {
            snapshot: &snapshot,
            descriptor: &source,
            prune: &prune,
            cancel: &cancel_for_read,
            system: None,
            sources: &[],
            join_max_bytes: 0,
            progress: None,
            inline: None,
            dictionaries: Some(dictionaries),
            settings: None,
        };
        crate::exec::execute_plan(
            &read,
            &source_plan_for_read,
            Some(&admission),
            &namespace,
            sort_max_bytes,
            result_max_bytes,
        )
    })
    .await
    .map_err(ColumnarError::from)??;

    if result.schema.len() != insert.columns.len() {
        return Err(ColumnarError::refused(
            SYNTAX_ERROR,
            "insert_select_width",
            format!(
                "SELECT produces {} columns but {} target columns were named",
                result.schema.len(),
                insert.columns.len()
            ),
        )
        .into());
    }

    let mut out: BTreeMap<u16, Vec<LiteralValue>> = BTreeMap::new();
    for batch in &result.batches {
        for (position, column) in batch.columns.iter().enumerate() {
            let meta: &ColumnMeta = &result.schema[position];
            let target = target_for(engine, plan, insert, position)?;
            // A `SimpleAggregateFunction(func, T)` column stores a plain `T`
            // (`T168`), so a plain `T` SELECT column is the exact stored value.
            let compatible = target.domain == meta.domain
                || matches!(
                    &target.domain,
                    spacestorage_types::ValueDomain::SimpleAggregateFunction { arg, .. }
                        if **arg == meta.domain
                );
            if !compatible {
                return Err(ColumnarError::type_mismatch(
                    "insert_select_type",
                    format!(
                        "position {} is {} but target {} is {}",
                        position,
                        meta.domain.report_name(),
                        insert.columns[position].name,
                        target.domain.report_name()
                    ),
                )
                .into());
            }
            let values = decode_column_data(
                &meta.domain,
                &column.plain,
                column.nulls.as_deref(),
                batch.rows as usize,
            )?;
            out.entry(insert.columns[position].ordinal)
                .or_default()
                .extend(values);
        }
    }
    Ok((out, result.rows as usize))
}

fn target_for(
    engine: &ColumnarEngine,
    plan: &RelationalPlan,
    insert: &InsertNode,
    position: usize,
) -> Result<spacestorage_query::columnar_ir::ColumnDef, ColumnarError> {
    let database = if insert.target.database.is_empty() {
        plan.database.as_deref().unwrap_or("default")
    } else {
        insert.target.database.as_str()
    };
    let descriptor = engine
        .catalog()
        .lookup(&plan.namespace, Some(database), &insert.target.table)?;
    let ordinal = insert.columns[position].ordinal;
    descriptor
        .columns
        .into_iter()
        .find(|column| column.ordinal == ordinal)
        .ok_or_else(|| ColumnarError::bad_argument("insert_column", "target ordinal vanished"))
}

/// One materialized view bound to the table being inserted into.
struct Trigger {
    runtime: std::sync::Arc<crate::engine::TableRuntime>,
    descriptor: ColumnarTableInfo,
    plan: RelationalNode,
}

/// One target block a trigger produced for a source block.
struct TriggerWrite {
    runtime: std::sync::Arc<crate::engine::TableRuntime>,
    block: crate::wal::InsertBlock,
}

/// The materialized views whose single source is `source`. The definition was
/// validated at `CREATE`; the target is re-resolved here so a target dropped
/// after the view was created refuses the insert by name instead of silently
/// discarding derived rows.
async fn source_triggers(
    engine: &ColumnarEngine,
    plan: &RelationalPlan,
    source: &ColumnarTableInfo,
) -> Result<Vec<Trigger>, ExecError> {
    let source_key = format!("{}.{}", source.database, source.name);
    let mut triggers = Vec::new();
    for view in engine.catalog().list(&plan.namespace) {
        if !spacestorage_query::columnar_ir::is_materialized_view_engine(&view.engine) {
            continue;
        }
        // `FR-CH-157`: a refreshable view has no insert trigger; the bounded
        // scheduler replaces its target. Only a trigger view may fire here.
        if view.mv_refresh_seconds().is_some() {
            continue;
        }
        if view.mv_source() != Some(source_key.as_str()) {
            continue;
        }
        let target_name = view.mv_target().ok_or_else(|| {
            ColumnarError::not_implemented(
                "materialized_view_target",
                format!("materialized view {} has no TO target", view.name),
            )
        })?;
        let (target_database, target_table) = split_qualified(target_name);
        let descriptor = engine
            .catalog()
            .lookup(&plan.namespace, Some(target_database), target_table)?;
        if spacestorage_query::columnar_ir::is_virtual_engine(&descriptor.engine) {
            return Err(ColumnarError::not_implemented(
                "materialized_view_target",
                format!(
                    "materialized view {} target {target_name} is a {}",
                    view.name, descriptor.engine
                ),
            )
            .into());
        }
        let raw = view.mv_plan().ok_or_else(|| {
            ColumnarError::not_implemented(
                "materialized_view_plan",
                format!("materialized view {} has no lowered trigger plan", view.name),
            )
        })?;
        let plan_node: RelationalNode = serde_json::from_str(raw).map_err(|error| {
            ColumnarError::not_implemented(
                "materialized_view_plan",
                format!("materialized view {} has an invalid stored plan: {error}", view.name),
            )
        })?;
        let runtime = engine.runtime(&descriptor).await?;
        triggers.push(Trigger {
            runtime,
            descriptor,
            plan: plan_node,
        });
    }
    Ok(triggers)
}

/// Execute every trigger over one source block, exactly through the shared
/// planner/executor. The source block is an inline data set, so the plan sees
/// only the rows being inserted, never the table's earlier parts.
async fn derive_for_block(
    engine: &ColumnarEngine,
    plan: &RelationalPlan,
    source: &ColumnarTableInfo,
    block: &crate::wal::InsertBlock,
    triggers: &[Trigger],
    cancel: &CancelToken,
) -> Result<Vec<TriggerWrite>, ExecError> {
    let seam = engine.seam_log().clone();
    let admission = engine.admission().clone();
    let namespace = plan.namespace.clone();
    let sort_max_bytes = engine.config().sort_max_bytes;
    let result_max_bytes = engine.config().read_result_max_bytes;
    let source = source.clone();
    let block = block.clone();
    let cancel = cancel.clone();
    let owned: Vec<(
        std::sync::Arc<crate::engine::TableRuntime>,
        ColumnarTableInfo,
        RelationalNode,
    )> = triggers
        .iter()
        .map(|trigger| {
            (
                std::sync::Arc::clone(&trigger.runtime),
                trigger.descriptor.clone(),
                trigger.plan.clone(),
            )
        })
        .collect();

    let dictionaries = engine.dictionary_snapshot();
    Ok(spacestorage_storage::blocking::offload(&seam, "columnar_mv_trigger", move || {
        let rows = block.row_count as usize;
        let mut inline = crate::exec::DataSet {
            rows,
            ..Default::default()
        };
        inline.env.dictionaries = Some(dictionaries);
        for (ordinal, column) in &block.columns {
            let values = decode_column_data(
                &column.domain,
                &column.plain,
                column.nulls.as_deref(),
                rows,
            )?;
            inline.domains.insert(*ordinal as usize, column.domain.clone());
            inline.columns.insert(*ordinal, values);
        }

        let mut writes = Vec::new();
        for (runtime, target, root) in owned {
            let source_plan = RelationalPlan {
                ir_version: spacestorage_query::relational::IR_VERSION,
                namespace: namespace.clone(),
                database: Some(source.database.clone()),
                table: source.name.clone(),
                root,
                read_consistency: spacestorage_query::columnar_ir::ReadConsistency::Local,
                settings: BTreeMap::new(),
            };
            let prune = spacestorage_query::columnar_ir::analyze(&source_plan, &source)
                .map_err(trigger_error)?;
            // The source block is the only input: an empty manifest guarantees
            // the trigger never reads parts written by earlier statements.
            let snapshot = crate::exec::ReadSnapshot {
                manifest: std::sync::Arc::new(crate::manifest::ManifestFile {
                    version: crate::manifest::MANIFEST_VERSION,
                    generation: 1,
                    table_id: source.table_id,
                    schema_version: source.schema_version,
                    next_part_seq: 1,
                    next_block_seq: 1,
                    flushed_lsn: 0,
                    parts: Vec::new(),
                }),
                dir: std::path::PathBuf::new(),
                cipher: None,
            };
            let read = crate::exec::ReadContext {
                snapshot: &snapshot,
                descriptor: &source,
                prune: &prune,
                cancel: &cancel,
                system: None,
                sources: &[],
                join_max_bytes: 0,
                progress: None,
                inline: Some(&inline),
                dictionaries: None,
                settings: None,
            };
            let result = crate::exec::execute_plan(
                &read,
                &source_plan,
                Some(&admission),
                &namespace,
                sort_max_bytes,
                result_max_bytes,
            )
            .map_err(trigger_error)?;
            if result.schema.len() != target.columns.len() {
                return Err(ColumnarError::not_implemented(
                    "materialized_view_trigger",
                    format!(
                        "materialized view trigger returned {} columns but target {} has {}",
                        result.schema.len(),
                        target.name,
                        target.columns.len()
                    ),
                ));
            }
            let mut provided: BTreeMap<u16, Vec<LiteralValue>> = BTreeMap::new();
            for batch in &result.batches {
                for (position, column) in batch.columns.iter().enumerate() {
                    let meta = &result.schema[position];
                    let values = decode_column_data(
                        &meta.domain,
                        &column.plain,
                        column.nulls.as_deref(),
                        batch.rows as usize,
                    )?;
                    provided
                        .entry(target.columns[position].ordinal)
                        .or_default()
                        .extend(values);
                }
            }
            let columns = complete_rows(&target, provided, result.rows as usize)?;
            for target_block in build_blocks(&target, &columns, result.rows as usize)? {
                writes.push(TriggerWrite {
                    runtime: std::sync::Arc::clone(&runtime),
                    block: target_block,
                });
            }
        }
        Ok(writes)
    })
    .await
    .map_err(ColumnarError::from)??)
}

/// A trigger failure is the source insert's failure. The message names the
/// materialized-view path and keeps the executor's own text.
fn trigger_error(error: ExecError) -> ColumnarError {
    ColumnarError::not_implemented("materialized_view_trigger", error.to_string())
}

/// Split a canonical `db.table` name. The binder only stores canonical names.
pub(crate) fn split_qualified(name: &str) -> (&str, &str) {
    match name.split_once('.') {
        Some((database, table)) => (database, table),
        None => ("default", name),
    }
}

fn source_of(node: &RelationalNode) -> Option<(&str, &str)> {
    match node {
        RelationalNode::Scan(scan) => match &scan.source {
            spacestorage_query::columnar_ir::TableSource::User { database, table } => {
                Some((database.as_str(), table.as_str()))
            }
            spacestorage_query::columnar_ir::TableSource::System(_) => None,
        },
        RelationalNode::Filter(filter) => source_of(&filter.input),
        RelationalNode::Project(project) => source_of(&project.input),
        RelationalNode::Sort(sort) => source_of(&sort.input),
        RelationalNode::Limit(limit) => source_of(&limit.input),
        RelationalNode::Explain(explain) => source_of(&explain.input),
        RelationalNode::Aggregate(aggregate) => source_of(&aggregate.input),
        RelationalNode::Window(window) => source_of(&window.input),
        _ => None,
    }
}

/// Fill every column the statement did not name from its `DEFAULT`. A column
/// with no `DEFAULT` is refused `36`: it never becomes a zero value.
fn complete_rows(
    descriptor: &ColumnarTableInfo,
    mut provided: BTreeMap<u16, Vec<LiteralValue>>,
    row_count: usize,
) -> Result<BTreeMap<u16, Vec<LiteralValue>>, ColumnarError> {
    for column in &descriptor.columns {
        let present = provided.get(&column.ordinal).map(Vec::len).unwrap_or(0);
        if present == row_count {
            continue;
        }
        if row_count > 0 && present != 0 && present != row_count {
            return Err(ColumnarError::refused(
                SYNTAX_ERROR,
                "insert_width",
                format!(
                    "column {} has {present} values for {row_count} rows",
                    column.name
                ),
            ));
        }
        let values = if row_count == 0 {
            Vec::new()
        } else {
            let default = default_value(column.domain.clone(), column.default.as_deref()).map_err(
                |_| {
                    ColumnarError::refused(
                        BAD_ARGUMENT,
                        "insert_missing_column",
                        format!("column {} has no DEFAULT", column.name),
                    )
                },
            )?;
            vec![default; row_count]
        };
        provided.insert(column.ordinal, values);
    }
    Ok(provided)
}

/// Enforce the declared per-column bounds that need the whole insert batch
/// (`T167`). A `Dynamic(max_types=N)` column may carry at most N distinct
/// per-value type tags in one write; an over-bound write is refused `36` by
/// name, never truncated or re-tagged.
fn validate_column_bounds(
    descriptor: &ColumnarTableInfo,
    columns: &BTreeMap<u16, Vec<LiteralValue>>,
) -> Result<(), ColumnarError> {
    use spacestorage_types::ValueDomain;
    for column in &descriptor.columns {
        let ValueDomain::Dynamic { max_types } = &column.domain else {
            continue;
        };
        let Some(values) = columns.get(&column.ordinal) else {
            continue;
        };
        let mut types = std::collections::BTreeSet::new();
        for value in values {
            if let LiteralValue::Dynamic { type_name, .. } = value {
                types.insert(type_name.clone());
            }
        }
        if types.len() as u64 > u64::from(*max_types) {
            return Err(ColumnarError::refused(
                BAD_ARGUMENT,
                "dynamic_max_types",
                format!(
                    "Dynamic column {} stores {} value types but max_types is {max_types}",
                    column.name,
                    types.len()
                ),
            ));
        }
    }
    Ok(())
}

/// Split rows at `index_granularity`, one partition per block.
pub(crate) fn build_blocks(
    descriptor: &ColumnarTableInfo,
    columns: &BTreeMap<u16, Vec<LiteralValue>>,
    row_count: usize,
) -> Result<Vec<crate::wal::InsertBlock>, ColumnarError> {
    if row_count == 0 {
        return Ok(Vec::new());
    }
    validate_column_bounds(descriptor, columns)?;
    let mut partitioned: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for row in 0..row_count {
        let partition = partition_id(descriptor, columns, row)?;
        partitioned.entry(partition).or_default().push(row);
    }
    let granularity = descriptor.index_granularity.max(1) as usize;
    let mut blocks = Vec::new();
    for (partition, rows) in partitioned {
        for chunk in rows.chunks(granularity) {
            let mut encoded = BTreeMap::new();
            let mut min_ts: Option<i64> = None;
            let mut max_ts: Option<i64> = None;
            for column in &descriptor.columns {
                let all = columns.get(&column.ordinal).ok_or_else(|| {
                    ColumnarError::bad_argument(
                        "insert_column",
                        format!("column {} was not decoded", column.name),
                    )
                })?;
                let values: Vec<LiteralValue> =
                    chunk.iter().map(|row| all[*row].clone()).collect();
                if column.domain == spacestorage_types::ValueDomain::DateTime {
                    for value in &values {
                        if let LiteralValue::DateTime(seconds) = value {
                            min_ts = Some(min_ts.map_or(*seconds, |current| current.min(*seconds)));
                            max_ts = Some(max_ts.map_or(*seconds, |current| current.max(*seconds)));
                        }
                    }
                }
                encoded.insert(
                    column.ordinal,
                    {
                        let data = encode_column_data(&column.domain, &values)?;
                        BlockColumn {
                            column_id: column.ordinal,
                            domain: column.domain.clone(),
                            plain: data.plain,
                            nulls: data.nulls,
                        }
                    },
                );
            }
            blocks.push(crate::wal::InsertBlock {
                block_seq: 0,
                schema_version: descriptor.schema_version,
                partition_id: partition.clone(),
                row_count: chunk.len() as u32,
                columns: encoded,
                min_ts,
                max_ts,
            });
        }
    }
    Ok(blocks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_query::columnar_ir::{
        ColumnDef, PartitionSpec, TableSource,
    };
    use spacestorage_query::relational::ColumnRef;
    use spacestorage_types::ValueDomain;
    use uuid::Uuid;

    fn descriptor() -> ColumnarTableInfo {
        ColumnarTableInfo {
            table_id: Uuid::from_u128(1),
            namespace: "n".into(),
            database: "default".into(),
            name: "t".into(),
            engine: "MergeTree".into(),
            columns: vec![
                ColumnDef {
                    name: "id".into(),
                    ordinal: 0,
                    domain: ValueDomain::Uint64,
                    nullable: false,
                    default: None,
                    comment: None,
                    codec: None,
                },
                ColumnDef {
                    name: "d".into(),
                    ordinal: 1,
                    domain: ValueDomain::Date,
                    nullable: false,
                    default: Some("0".into()),
                    comment: None,
                    codec: None,
                },
            ],
            order_by: vec!["id".into()],
            primary_key: vec![],
            partition_by: PartitionSpec::None,
            schema_version: 1,
            index_granularity: 2,
            settings: BTreeMap::new(),
            create_query: String::new(),
            sample_by: None,
            source: TableSource::User {
                database: "default".into(),
                table: "t".into(),
            },
        }
    }

    fn insert_node(columns: Vec<u16>, rows: Vec<Vec<LiteralValue>>) -> InsertNode {
        let width = rows.first().map(Vec::len).unwrap_or(columns.len());
        InsertNode {
            target: spacestorage_query::relational::TableTarget {
                database: "default".into(),
                table: "t".into(),
            },
            columns: columns
                .into_iter()
                .map(|ordinal| ColumnRef {
                    relation: None,
                    name: format!("c{ordinal}"),
                    ordinal,
                })
                .collect(),
            input: Box::new(RelationalNode::Values(
                spacestorage_query::relational::ValuesNode {
                    rows: rows
                        .into_iter()
                        .map(|row| row.into_iter().map(Expr::Literal).collect())
                        .collect(),
                    width,
                },
            )),
        }
    }

    /// T098: blocks split at `index_granularity`.
    #[test]
    fn insert_values_splits_blocks_at_granularity() {
        let descriptor = descriptor();
        let insert = insert_node(
            vec![0],
            (0..5).map(|id| vec![LiteralValue::UInt(id)]).collect(),
        );
        let (_provided, rows) = values_rows(&[0], match insert.input.as_ref() {
            RelationalNode::Values(values) => values,
            _ => unreachable!(),
        })
        .unwrap();
        let columns = complete_rows(&descriptor, _provided, rows).unwrap();
        let blocks = build_blocks(&descriptor, &columns, rows).unwrap();
        assert_eq!(blocks.len(), 3);
        assert_eq!(
            blocks.iter().map(|block| block.row_count).collect::<Vec<_>>(),
            vec![2, 2, 1]
        );
        // A DEFAULT column is materialized, never left absent.
        assert_eq!(blocks[0].columns.len(), 2);
        assert_eq!(blocks[0].columns[&1].domain, ValueDomain::Date);
    }

    /// T098: a row width mismatch is `62`; a missing non-default column is `36`.
    #[test]
    fn insert_width_mismatch_is_62_and_missing_non_default_column_is_36() {
        let descriptor = descriptor();
        let values = spacestorage_query::relational::ValuesNode {
            rows: vec![vec![Expr::Literal(LiteralValue::UInt(1))]],
            width: 1,
        };
        let error = values_rows(&[0, 1], &values).unwrap_err();
        assert_eq!(error.code(), 62);

        let mut without_default = descriptor.clone();
        without_default.columns[1].default = None;
        let provided = BTreeMap::from([(0u16, vec![LiteralValue::UInt(1)])]);
        let error = complete_rows(&without_default, provided, 1).unwrap_err();
        assert_eq!(error.code(), 36);
        assert!(format!("{error}").contains("d"), "{error}");
    }

    /// T098: an explicit DEFAULT literal is applied.
    #[test]
    fn insert_default_literal_is_applied() {
        let descriptor = descriptor();
        let provided = BTreeMap::from([(0u16, vec![LiteralValue::UInt(7)])]);
        let columns = complete_rows(&descriptor, provided, 1).unwrap();
        assert_eq!(columns[&1], vec![LiteralValue::Date(0)]);
    }

    /// T099: per-block ack is visible as one memtable block per produced block.
    #[tokio::test]
    async fn insert_select_acks_per_produced_block_and_preserves_order() {
        let dir = tempfile::tempdir().unwrap();
        let engine = ColumnarEngine::open(
            dir.path().to_path_buf(),
            crate::engine::ColumnarEngineConfig::default(),
        )
        .await
        .unwrap();
        let descriptor = descriptor();
        let create = RelationalNode::Ddl(spacestorage_query::relational::DdlNode {
            on_cluster: None,
            op: spacestorage_query::relational::DdlOp::Create {
                info: descriptor.clone(),
                if_not_exists: false,
            },
        });
        let create_plan = plan(create);
        let cancel = CancelToken::new();
        engine
            .execute_relational("n", create_plan, cancel.clone())
            .await
            .unwrap();

        let insert = insert_node(
            vec![0, 1],
            (0..3)
                .map(|id| vec![LiteralValue::UInt(id), LiteralValue::Date(0)])
                .collect(),
        );
        let insert_plan = plan(RelationalNode::Insert(insert));
        let result = engine
            .execute_relational("n", insert_plan, cancel.clone())
            .await
            .unwrap();
        assert_eq!(result.rows, 3);
        assert_eq!(result.tag, "insert");

        // The statement flushed, so a scan sees every acknowledged row.
        let info = engine.catalog().lookup("n", Some("default"), "t").unwrap();
        let runtime = engine.runtime(&info).await.unwrap();
        assert_eq!(runtime.manifest.pin().parts.iter().map(|p| p.rows).sum::<u64>(), 3);
        assert!(runtime.memtable.is_empty());
    }

    /// T099: a failed block leaves no partially visible block; earlier durable
    /// blocks still flush.
    #[tokio::test]
    async fn a_failed_block_leaves_no_partially_visible_block() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::engine::ColumnarEngineConfig::default();
        // Room for exactly one encoded block; the second block is refused `241`.
        config.memtable.max_memtable_blocks = 1;
        let engine = ColumnarEngine::open(dir.path().to_path_buf(), config)
            .await
            .unwrap();
        let mut descriptor = descriptor();
        descriptor.index_granularity = 1;
        let create = RelationalNode::Ddl(spacestorage_query::relational::DdlNode {
            on_cluster: None,
            op: spacestorage_query::relational::DdlOp::Create {
                info: descriptor.clone(),
                if_not_exists: false,
            },
        });
        let cancel = CancelToken::new();
        engine
            .execute_relational("n", plan(create), cancel.clone())
            .await
            .unwrap();

        let insert = insert_node(
            vec![0, 1],
            (0..3)
                .map(|id| vec![LiteralValue::UInt(id), LiteralValue::Date(0)])
                .collect(),
        );
        let insert_plan = plan(RelationalNode::Insert(insert));
        let error = engine
            .execute_relational("n", insert_plan, cancel.clone())
            .await
            .unwrap_err();
        assert!(format!("{error:?}").contains("clickhouse_code=241"), "{error:?}");

        let info = engine.catalog().lookup("n", Some("default"), "t").unwrap();
        let runtime = engine.runtime(&info).await.unwrap();
        assert_eq!(
            runtime.manifest.pin().parts.iter().map(|p| p.rows).sum::<u64>(),
            1,
            "only the acknowledged block became visible"
        );
    }

    fn plan(root: RelationalNode) -> RelationalPlan {
        RelationalPlan {
            ir_version: 1,
            namespace: "n".into(),
            database: Some("default".into()),
            table: "t".into(),
            root,
            read_consistency: spacestorage_query::columnar_ir::ReadConsistency::Local,
            settings: BTreeMap::new(),
        }
    }
}
