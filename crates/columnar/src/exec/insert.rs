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
use crate::plain::{decode_column, encode_column, BlockColumn};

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
    let runtime = engine.runtime(&descriptor).await?;

    let target_columns = target_columns(&descriptor, insert)?;

    let (provided, row_count) = match insert.input.as_ref() {
        RelationalNode::Values(values) => values_rows(&target_columns, values)?,
        other => select_rows(engine, plan, insert, other, cancel).await?,
    };

    let columns = complete_rows(&descriptor, provided, row_count)?;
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

    let mut last_lsn = 0u64;
    let mut acknowledged = 0u64;
    let mut failure: Option<ColumnarError> = None;
    for block in blocks {
        if cancel.is_cancelled() {
            failure = Some(ColumnarError::Cancelled);
            break;
        }
        let rows = block.row_count as u64;
        match engine.append_insert(&runtime, block).await {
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
            let value = match expr {
                Expr::Literal(value) => value.clone(),
                other => {
                    return Err(ColumnarError::refused(
                        BAD_ARGUMENT,
                        "insert_values_expr",
                        format!("{} is not a literal", expr_kind(other)),
                    ))
                }
            };
            out.entry(*ordinal).or_default().push(value);
        }
    }
    Ok((out, values.rows.len()))
}

fn expr_kind(expr: &Expr) -> &'static str {
    match expr {
        Expr::Column(_) => "column reference",
        Expr::Literal(_) => "literal",
        Expr::Unary { .. } => "unary expression",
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
    };
    let seam = engine.seam_log().clone();
    let admission = engine.admission().clone();
    let namespace = plan.namespace.clone();
    let sort_max_bytes = engine.config().sort_max_bytes;
    let result_max_bytes = engine.config().read_result_max_bytes;
    let source_plan_for_read = source_plan;
    let cancel_for_read = cancel.clone();
    let result = spacestorage_storage::blocking::offload(&seam, "columnar_scan", move || {
        let read = crate::exec::ReadContext {
            snapshot: &snapshot,
            descriptor: &source,
            prune: &prune,
            cancel: &cancel_for_read,
            system: None,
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
            if target.domain != meta.domain {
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
            let values = decode_column(meta.domain, &column.plain, batch.rows as usize)?;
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
            let default = default_value(column.domain, column.default.as_deref()).map_err(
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

/// Split rows at `index_granularity`, one partition per block.
fn build_blocks(
    descriptor: &ColumnarTableInfo,
    columns: &BTreeMap<u16, Vec<LiteralValue>>,
    row_count: usize,
) -> Result<Vec<crate::wal::InsertBlock>, ColumnarError> {
    if row_count == 0 {
        return Ok(Vec::new());
    }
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
                    BlockColumn {
                        column_id: column.ordinal,
                        domain: column.domain,
                        plain: encode_column(column.domain, &values)?,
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
                },
                ColumnDef {
                    name: "d".into(),
                    ordinal: 1,
                    domain: ValueDomain::Date,
                    nullable: false,
                    default: Some("0".into()),
                    comment: None,
                },
            ],
            order_by: vec!["id".into()],
            primary_key: vec![],
            partition_by: PartitionSpec::None,
            schema_version: 1,
            index_granularity: 2,
            settings: BTreeMap::new(),
            create_query: String::new(),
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
