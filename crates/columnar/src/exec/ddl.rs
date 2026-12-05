//! `CREATE`/`DROP` execution (`025` T102).
//!
//! A `CREATE` is durable before it is visible: `CCP1 CreateTable` reaches
//! `fdatasync` (S13), then the catalog gains the descriptor, then the runtime is
//! registered. A `DROP` is a durable tombstone (S14) before the catalog entry
//! disappears; removing the directory afterwards is best effort because the
//! tombstone already makes replay ignore the table.

use spacestorage_query::capability::ColumnarResult;
use spacestorage_query::columnar_ir::{ColumnarTableInfo, PartitionSpec};
use spacestorage_query::relational::{DdlNode, DdlOp, RelationalPlan};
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
    let database = if info.database.is_empty() {
        plan.database.clone().unwrap_or_else(|| "default".into())
    } else {
        info.database.clone()
    };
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
    descriptor.table_id = uuid::Uuid::now_v7();
    descriptor.schema_version = 1;
    descriptor.source = spacestorage_query::columnar_ir::TableSource::User {
        database: database.clone(),
        table: descriptor.name.clone(),
    };
    if descriptor.create_query.is_empty() {
        descriptor.create_query = render_create(&descriptor);
    }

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

    engine
        .append_drop(existing.table_id, existing.schema_version)
        .await?;
    engine.catalog().drop_table(
        &plan.namespace,
        Some(&existing.database),
        &existing.name,
    );
    engine.remove_runtime(existing.table_id);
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

/// Refuse a descriptor the engine cannot honor, before anything is durable.
pub fn validate_create(info: &ColumnarTableInfo) -> Result<(), ColumnarError> {
    if !info.engine.eq_ignore_ascii_case("MergeTree") {
        return Err(ColumnarError::not_implemented(
            "create_engine",
            format!("engine {} is not built in W1", info.engine),
        ));
    }
    if info.columns.is_empty() {
        return Err(ColumnarError::bad_argument(
            "create_columns",
            "a table needs at least one column",
        ));
    }
    for column in &info.columns {
        if !is_w1_domain(column.domain) {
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
        if column.domain == spacestorage_types::ValueDomain::Float64
            && (info.order_by.contains(&column.name) || info.primary_key.contains(&column.name))
        {
            return Err(ColumnarError::bad_argument(
                "order_by",
                format!("Float64 column {} cannot be a key", column.name),
            ));
        }
    }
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
    if !(1..=1_048_576).contains(&info.index_granularity) {
        return Err(ColumnarError::bad_argument(
            "index_granularity",
            format!("{} is out of range", info.index_granularity),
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

fn render_create(info: &ColumnarTableInfo) -> String {
    let columns = info
        .columns
        .iter()
        .map(|column| {
            format!(
                "{} {}",
                column.name,
                crate::plain::clickhouse_type_name(column.domain)
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let partition = match &info.partition_by {
        PartitionSpec::None => String::new(),
        PartitionSpec::ToYYYYMM { column } => format!(" PARTITION BY toYYYYMM({column})"),
        PartitionSpec::ToYYYYMMDD { column } => format!(" PARTITION BY toYYYYMMDD({column})"),
        PartitionSpec::Column { column } => format!(" PARTITION BY {column}"),
    };
    format!(
        "CREATE TABLE {} ({columns}) ENGINE = MergeTree{partition} ORDER BY ({})",
        info.name,
        info.order_by.join(", ")
    )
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
            }],
            order_by: vec!["id".into()],
            primary_key: vec![],
            partition_by: PartitionSpec::None,
            schema_version: 1,
            index_granularity: 8192,
            settings: BTreeMap::new(),
            create_query: String::new(),
            source: spacestorage_query::columnar_ir::TableSource::User {
                database: "default".into(),
                table: "t".into(),
            },
        }
    }

    /// T096: only MergeTree is accepted, and the refusal names the engine.
    #[test]
    fn non_mergetree_engine_is_refused_by_name_48() {
        let error = validate_create(&info("ReplacingMergeTree")).unwrap_err();
        assert_eq!(error.code(), 48);
        assert!(format!("{error}").contains("ReplacingMergeTree"), "{error}");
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
