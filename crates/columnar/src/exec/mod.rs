//! Relational read path over columnar parts (T088–T095).
//!
//! The executor consumes the `ColumnarPrune` produced by
//! `spacestorage_query::columnar_ir::analyze`; it never re-derives pruning.

pub mod ddl;
pub mod filter;
pub mod insert;
pub mod limit;
pub mod project;
pub mod scan;
pub mod sort;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

use spacestorage_query::admission::{AdmissionController, AdmissionToken};
use spacestorage_query::capability::{ColumnarResult, ColumnMeta, EncodedColumn};

use spacestorage_query::columnar_ir::{ColumnarPrune, ColumnarTableInfo};
use spacestorage_query::relational::{Expr, RelationalNode, RelationalPlan};
use spacestorage_query::{CancelToken, ExecError};
use spacestorage_types::ValueDomain;

use crate::error::ColumnarError;
use crate::manifest::ManifestFile;
use crate::plain::encode_column;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ScanCounters {
    pub parts_read: u64,
    pub granules_read: u64,
    pub rows_read: u64,
    pub bytes_read: u64,
}

/// Decoded statement data, keyed by the ordinal each stage uses.
#[derive(Debug, Default, Clone)]
pub struct DataSet {
    pub domains: BTreeMap<usize, ValueDomain>,
    pub columns: BTreeMap<u16, Vec<spacestorage_query::relational::LiteralValue>>,
    pub rows: usize,
    pub counters: ScanCounters,
}

impl DataSet {
    /// Keep exactly `rows`, in order. Every column is filtered together.
    pub fn select_rows(&mut self, rows: &[usize]) {
        for values in self.columns.values_mut() {
            *values = rows.iter().map(|row| values[*row].clone()).collect();
        }
        self.rows = rows.len();
    }
}

/// Approximate heap bytes one decoded value holds, including the `LiteralValue`
/// tag itself. Used by the read result budget (`T237`); it is an accounting
/// estimate, deliberately conservative for strings, never a wire size.
pub fn literal_bytes(value: &spacestorage_query::relational::LiteralValue) -> u64 {
    use spacestorage_query::relational::LiteralValue;
    let payload = match value {
        LiteralValue::String(text) => text.len() as u64,
        LiteralValue::FixedString(bytes) => bytes.len() as u64,
        LiteralValue::UInt(_)
        | LiteralValue::Int(_)
        | LiteralValue::Float(_)
        | LiteralValue::Date(_)
        | LiteralValue::DateTime(_) => 0,
    };
    24 + payload
}

/// The per-statement result budget (`T237`, FR-CH-190 / NFR-CH-003).
///
/// A `SELECT` may not buffer an unbounded result: every decoded granule is
/// charged here before the scan continues, and the charge grows the statement's
/// admission token so the node-wide memory cap sees the buffer. Crossing the
/// declared budget (or the node cap) refuses `241` while the buffer is still
/// bounded by one granule. A `max` of `0` means "no declared budget" and still
/// charges admission when a token exists.
pub struct ResultBudget {
    token: Option<AdmissionToken>,
    charged: u64,
    max: u64,
}

impl ResultBudget {
    pub fn new(token: Option<AdmissionToken>, max: u64) -> Self {
        Self {
            token,
            charged: 0,
            max,
        }
    }

    /// A budget with no admission token and no declared cap, for callers that
    /// have already bounded the read (tests, the raw insert source).
    pub fn unbounded() -> Self {
        Self::new(None, 0)
    }

    pub fn charged(&self) -> u64 {
        self.charged
    }

    pub fn charge(&mut self, bytes: u64) -> Result<(), ColumnarError> {
        let next = self.charged.saturating_add(bytes);
        let declared = self.max;
        if declared > 0 && next > declared {
            return Err(ColumnarError::quota("read_result", next, declared));
        }
        if let Some(token) = self.token.as_mut() {
            token.grow(bytes).map_err(|error| {
                let limit = match error {
                    ExecError::Admission { max, .. } => max,
                    _ => declared.max(next),
                };
                ColumnarError::quota("read_result", next, limit)
            })?;
        }
        self.charged = next;
        Ok(())
    }
}

/// One pinned manifest generation plus the directory its parts live in.
#[derive(Debug, Clone)]
pub struct ReadSnapshot {
    pub manifest: Arc<ManifestFile>,
    pub dir: PathBuf,
}

/// Everything a stage needs. The prune comes from `analyze`, never re-derived.
pub struct ReadContext<'a> {
    pub snapshot: &'a ReadSnapshot,
    pub descriptor: &'a ColumnarTableInfo,
    pub prune: &'a ColumnarPrune,
    pub cancel: &'a CancelToken,
    /// Live rows for a `TableSource::System` descriptor. `None` means the
    /// engine has no source for it, which is a refusal, never an empty success.
    pub system: Option<&'a crate::system::RowSet>,
}

/// Execute a W1 `SELECT` plan. `admission` bounds concurrent statements; the
/// token is released on every return path. `result_max_bytes` is the declared
/// bound on the buffered result (`T237`); `0` means the caller supplied its own.
pub fn execute_plan(
    ctx: &ReadContext<'_>,
    plan: &RelationalPlan,
    admission: Option<&AdmissionController>,
    namespace: &str,
    sort_max_bytes: u64,
    result_max_bytes: u64,
) -> Result<ColumnarResult, ExecError> {
    let token = match admission {
        Some(controller) => Some(controller.try_acquire(namespace, 0)?),
        None => None,
    };
    let mut budget = ResultBudget::new(token, result_max_bytes);
    if ctx.cancel.is_cancelled() {
        return Err(ColumnarError::Cancelled.into());
    }

    let mut needed = BTreeSet::new();
    collect_needed(&plan.root, &mut needed);
    if needed.is_empty() {
        for column in &ctx.descriptor.columns {
            needed.insert(column.ordinal);
        }
    }
    for ordinal in &ctx.prune.projected_columns {
        needed.insert(*ordinal);
    }
    let needed: Vec<u16> = needed.into_iter().collect();

    let has_filter = has_filter(&plan.root);
    let stop_after = if has_filter { None } else { ctx.prune.limit_hint.map(|hint| hint as usize) };

    let (mut data, mut schema, mut keys, projected) =
        run(ctx, &plan.root, &needed, stop_after, sort_max_bytes, &mut budget)?;
    if !projected {
        let items: Vec<spacestorage_query::relational::Projection> = ctx
            .prune
            .projected_columns
            .iter()
            .filter_map(|ordinal| {
                ctx.descriptor
                    .columns
                    .iter()
                    .find(|column| column.ordinal == *ordinal)
                    .map(|column| spacestorage_query::relational::Projection {
                        expr: Expr::Column(spacestorage_query::relational::ColumnRef {
                            relation: None,
                            name: column.name.clone(),
                            ordinal: column.ordinal,
                        }),
                        alias: None,
                    })
            })
            .collect();
        let (projected_data, projected_schema) = project::apply(data, &items, ctx.descriptor)?;
        data = projected_data;
        schema = projected_schema;
        keys = (0..items.len() as u16).collect();
    }

    // T230: one batch per granule, never one collapsed block for the whole
    // statement. The executor has already materialized the rows, so the
    // `index_granularity` chunk is the part's block contract (wire-refusals
    // §5.3: "one block per granule for Native") applied to the result stream.
    let granularity = ctx.descriptor.index_granularity.max(1) as usize;
    let mut batches = Vec::new();
    let mut start = 0usize;
    while start < data.rows {
        let end = (start + granularity).min(data.rows);
        let mut columns = Vec::with_capacity(schema.len());
        for (position, meta) in schema.iter().enumerate() {
            let key = *keys.get(position).ok_or_else(|| {
                ColumnarError::bad_argument("result_schema", "missing output key")
            })?;
            let values = data.columns.get(&key).ok_or_else(|| {
                ColumnarError::bad_argument("result_column", format!("missing ordinal {key}"))
            })?;
            columns.push(EncodedColumn {
                ordinal: position as u16,
                domain: meta.domain,
                plain: encode_column(meta.domain, &values[start..end])?,
                nulls: None,
            });
        }
        batches.push(spacestorage_query::capability::ColumnBatch {
            rows: (end - start) as u32,
            columns,
        });
        start = end;
    }
    // T239: a zero-row result still has a shape. Emit one zero-row batch that
    // carries the schema columns, so Native writes a header block with names and
    // types instead of a 0-column block.
    if data.rows == 0 && !schema.is_empty() {
        let columns = schema
            .iter()
            .enumerate()
            .map(|(position, meta)| EncodedColumn {
                ordinal: position as u16,
                domain: meta.domain,
                plain: Vec::new(),
                nulls: None,
            })
            .collect();
        batches.push(spacestorage_query::capability::ColumnBatch { rows: 0, columns });
    }
    Ok(ColumnarResult {
        schema,
        batches,
        tag: "select".into(),
        rows: data.rows as u64,
        counters: spacestorage_query::capability::ColumnarReadCounters {
            parts_read: data.counters.parts_read,
            granules_read: data.counters.granules_read,
            rows_read: data.counters.rows_read,
            bytes_read: data.counters.bytes_read,
        },
    })
}

/// Read the plan and return the raw `DataSet` without encoding a result.
/// `INSERT ... SELECT` consumes this so the same scan/filter/sort path feeds the
/// write side; there is no second reader.
pub(crate) fn read_raw(
    ctx: &ReadContext<'_>,
    plan: &RelationalPlan,
    sort_max_bytes: u64,
    result_max_bytes: u64,
) -> Result<DataSet, ColumnarError> {
    let mut needed = BTreeSet::new();
    collect_needed(&plan.root, &mut needed);
    if needed.is_empty() {
        for column in &ctx.descriptor.columns {
            needed.insert(column.ordinal);
        }
    }
    for ordinal in &ctx.prune.projected_columns {
        needed.insert(*ordinal);
    }
    let needed: Vec<u16> = needed.into_iter().collect();
    let has_filter = has_filter(&plan.root);
    let stop_after = if has_filter { None } else { ctx.prune.limit_hint.map(|hint| hint as usize) };
    let mut budget = ResultBudget::new(None, result_max_bytes);
    let (data, _, _, _) =
        run(ctx, &plan.root, &needed, stop_after, sort_max_bytes, &mut budget)?;
    Ok(data)
}

fn run(
    ctx: &ReadContext<'_>,
    node: &RelationalNode,
    needed: &[u16],
    stop_after: Option<usize>,
    sort_max_bytes: u64,
    budget: &mut ResultBudget,
) -> Result<(DataSet, Vec<ColumnMeta>, Vec<u16>, bool), ColumnarError> {
    match node {
        RelationalNode::Scan(_) => {
            let data = scan::scan(ctx, needed, stop_after, budget)?;
            let mut schema = Vec::with_capacity(needed.len());
            for ordinal in needed {
                let definition = ctx
                    .descriptor
                    .columns
                    .iter()
                    .find(|column| column.ordinal == *ordinal)
                    .ok_or_else(|| {
                        ColumnarError::bad_argument(
                            "scan_projection",
                            format!("ordinal {ordinal} is not in the descriptor"),
                        )
                    })?;
                schema.push(ColumnMeta {
                    name: definition.name.clone(),
                    domain: definition.domain,
                    nullable: definition.nullable,
                });
            }
            Ok((data, schema, needed.to_vec(), false))
        }
        RelationalNode::Filter(filter) => {
            let (mut data, schema, keys, projected) =
                run(ctx, &filter.input, needed, stop_after, sort_max_bytes, budget)?;
            filter::apply(&mut data, &filter.predicate)?;
            Ok((data, schema, keys, projected))
        }
        RelationalNode::Project(project) => {
            let (data, _, _, _) =
                run(ctx, &project.input, needed, stop_after, sort_max_bytes, budget)?;
            let (data, schema) = project::apply(data, &project.items, ctx.descriptor)?;
            let keys: Vec<u16> = (0..project.items.len() as u16).collect();
            Ok((data, schema, keys, true))
        }
        RelationalNode::Sort(sort) => {
            let (mut data, schema, keys, projected) =
                run(ctx, &sort.input, needed, stop_after, sort_max_bytes, budget)?;
            sort::apply(&mut data, &sort.keys, ctx.prune.limit_hint.map(|hint| hint as usize), sort_max_bytes)?;
            Ok((data, schema, keys, projected))
        }
        RelationalNode::Limit(limit) => {
            let (mut data, schema, keys, projected) =
                run(ctx, &limit.input, needed, stop_after, sort_max_bytes, budget)?;
            limit::apply(&mut data, limit.limit, limit.offset)?;
            Ok((data, schema, keys, projected))
        }
        RelationalNode::Join(_) => Err(ColumnarError::not_implemented(
            "relational:join",
            "W1 SELECT has no joins",
        )),
        RelationalNode::Aggregate(_) => Err(ColumnarError::not_implemented(
            "relational:aggregate",
            "W1 SELECT has no aggregation",
        )),
        RelationalNode::Window(_) => Err(ColumnarError::not_implemented(
            "relational:window",
            "W1 SELECT has no windows",
        )),
        RelationalNode::SetOp(_) => Err(ColumnarError::not_implemented(
            "relational:setop",
            "W1 SELECT has no set operations",
        )),
        RelationalNode::Values(_) => Err(ColumnarError::not_implemented(
            "relational:values",
            "VALUES is an insert source, not a SELECT",
        )),
        RelationalNode::Ddl(_) => Err(ColumnarError::not_implemented(
            "relational:ddl",
            "DDL goes through the DDL path",
        )),
        RelationalNode::Insert(_) => Err(ColumnarError::not_implemented(
            "relational:insert",
            "INSERT goes through the insert path",
        )),
        RelationalNode::Explain(explain) => {
            run(ctx, &explain.input, needed, stop_after, sort_max_bytes, budget)
        }
    }
}

fn collect_needed(node: &RelationalNode, out: &mut BTreeSet<u16>) {
    match node {
        RelationalNode::Scan(scan) => {
            for column in &scan.projection {
                out.insert(column.ordinal);
            }
        }
        RelationalNode::Values(values) => {
            for row in &values.rows {
                for expr in row {
                    collect_expr(expr, out);
                }
            }
        }
        RelationalNode::Filter(filter) => {
            collect_expr(&filter.predicate, out);
            collect_needed(&filter.input, out);
        }
        RelationalNode::Project(project) => {
            for item in &project.items {
                collect_expr(&item.expr, out);
            }
            collect_needed(&project.input, out);
        }
        RelationalNode::Sort(sort) => {
            for key in &sort.keys {
                collect_expr(&key.expr, out);
            }
            collect_needed(&sort.input, out);
        }
        RelationalNode::Limit(limit) => collect_needed(&limit.input, out),
        RelationalNode::Insert(insert) => collect_needed(&insert.input, out),
        RelationalNode::Explain(explain) => collect_needed(&explain.input, out),
        RelationalNode::Ddl(_)
        | RelationalNode::Join(_)
        | RelationalNode::Aggregate(_)
        | RelationalNode::Window(_)
        | RelationalNode::SetOp(_) => {}
    }
}

fn collect_expr(expr: &Expr, out: &mut BTreeSet<u16>) {
    match expr {
        Expr::Column(column) => {
            out.insert(column.ordinal);
        }
        Expr::Literal(_) => {}
        Expr::Unary { expr, .. } => collect_expr(expr, out),
        Expr::Binary { left, right, .. } => {
            collect_expr(left, out);
            collect_expr(right, out);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_expr(expr, out);
            collect_expr(low, out);
            collect_expr(high, out);
        }
        Expr::InList { expr, list, .. } => {
            collect_expr(expr, out);
            for item in list {
                collect_expr(item, out);
            }
        }
    }
}

fn has_filter(node: &RelationalNode) -> bool {
    match node {
        RelationalNode::Filter(_) => true,
        RelationalNode::Limit(limit) => has_filter(&limit.input),
        RelationalNode::Sort(sort) => has_filter(&sort.input),
        RelationalNode::Project(project) => has_filter(&project.input),
        RelationalNode::Explain(explain) => has_filter(&explain.input),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_query::admission::AdmissionLimits;
    use spacestorage_query::relational::{ColumnRef, JoinNode};
    use uuid::Uuid;

    fn descriptor() -> ColumnarTableInfo {
        ColumnarTableInfo {
            table_id: Uuid::from_u128(1),
            namespace: "n".into(),
            database: "db".into(),
            name: "t".into(),
            engine: "MergeTree".into(),
            columns: vec![spacestorage_query::columnar_ir::ColumnDef {
                name: "id".into(),
                ordinal: 0,
                domain: ValueDomain::Uint64,
                nullable: false,
                default: None,
                comment: None,
            }],
            order_by: vec!["id".into()],
            primary_key: vec!["id".into()],
            partition_by: spacestorage_query::columnar_ir::PartitionSpec::None,
            schema_version: 1,
            index_granularity: 2,
            settings: BTreeMap::new(),
            create_query: String::new(),
            source: spacestorage_query::columnar_ir::TableSource::User {
                database: "db".into(),
                table: "t".into(),
            },
        }
    }

    fn plan(node: RelationalNode) -> RelationalPlan {
        RelationalPlan {
            ir_version: 1,
            namespace: "n".into(),
            database: Some("db".into()),
            table: "t".into(),
            root: node,
            read_consistency: spacestorage_query::columnar_ir::ReadConsistency::Local,
            settings: BTreeMap::new(),
        }
    }

    fn empty_ctx<'a>(
        snapshot: &'a ReadSnapshot,
        descriptor: &'a ColumnarTableInfo,
        prune: &'a ColumnarPrune,
        cancel: &'a CancelToken,
    ) -> ReadContext<'a> {
        ReadContext {
            snapshot,
            descriptor,
            prune,
            cancel,
            system: None,
        }
    }

    /// T088: a declared-but-unimplemented node is refused `48` by name.
    #[test]
    fn exec_refuses_a_declared_but_unimplemented_node_48() {
        let snapshot = ReadSnapshot {
            manifest: Arc::new(ManifestFile {
                version: crate::manifest::MANIFEST_VERSION,
                generation: 1,
                table_id: Uuid::from_u128(1),
                schema_version: 1,
                next_part_seq: 1,
                next_block_seq: 1,
                flushed_lsn: 0,
                parts: Vec::new(),
            }),
            dir: PathBuf::from("/nonexistent"),
        };
        let descriptor = descriptor();
        let prune = ColumnarPrune {
            table: "t".into(),
            partitions: Vec::new(),
            partition_pruned: false,
            key_ranges: Vec::new(),
            projected_columns: vec![0],
            limit_hint: None,
            read_columns: 1,
            source: source_user(),
        };
        let cancel = CancelToken::new();
        let ctx = empty_ctx(&snapshot, &descriptor, &prune, &cancel);
        let join = RelationalNode::Join(JoinNode {
            left: Box::new(RelationalNode::Scan(
                spacestorage_query::relational::ScanNode {
                    source: source_user(),
                    projection: vec![ColumnRef {
                        relation: None,
                        name: "id".into(),
                        ordinal: 0,
                    }],
                    alias: None,
                },
            )),
            right: Box::new(RelationalNode::Scan(
                spacestorage_query::relational::ScanNode {
                    source: source_user(),
                    projection: vec![ColumnRef {
                        relation: None,
                        name: "id".into(),
                        ordinal: 0,
                    }],
                    alias: None,
                },
            )),
            kind: spacestorage_query::request::JoinKind::Inner,
            on: Vec::new(),
        });
        let error = execute_plan(&ctx, &plan(join), None, "n", 1u64 << 20, 1u64 << 30).unwrap_err();
        let text = format!("{error:?}");
        assert!(text.contains("clickhouse_code=48") || text.contains("relational:join"), "{text}");
    }

    fn source_user() -> spacestorage_query::columnar_ir::TableSource {
        spacestorage_query::columnar_ir::TableSource::User {
            database: "db".into(),
            table: "t".into(),
        }
    }

    /// T088: cancellation returns promptly and releases the admission slot.
    #[tokio::test]
    async fn cancel_stops_a_scan_within_the_deadline_and_releases_the_slot() {
        let limits = AdmissionLimits {
            max_concurrent_per_node: 1,
            max_concurrent_per_namespace: 1,
            max_memory: 1 << 20,
            spill: false,
        };
        let admission = AdmissionController::new(limits);
        let snapshot = ReadSnapshot {
            manifest: Arc::new(ManifestFile {
                version: crate::manifest::MANIFEST_VERSION,
                generation: 1,
                table_id: Uuid::from_u128(1),
                schema_version: 1,
                next_part_seq: 1,
                next_block_seq: 1,
                flushed_lsn: 0,
                parts: Vec::new(),
            }),
            dir: PathBuf::from("/nonexistent"),
        };
        let descriptor = descriptor();
        let prune = ColumnarPrune {
            table: "t".into(),
            partitions: Vec::new(),
            partition_pruned: false,
            key_ranges: Vec::new(),
            projected_columns: vec![0],
            limit_hint: None,
            read_columns: 1,
            source: source_user(),
        };
        let cancel = CancelToken::new();
        cancel.cancel();
        let ctx = empty_ctx(&snapshot, &descriptor, &prune, &cancel);
        let scan = RelationalNode::Scan(spacestorage_query::relational::ScanNode {
            source: source_user(),
            projection: vec![ColumnRef {
                relation: None,
                name: "id".into(),
                ordinal: 0,
            }],
            alias: None,
        });
        let error = execute_plan(&ctx, &plan(scan), Some(&admission), "n", 1u64 << 20, 1u64 << 30).unwrap_err();
        assert!(format!("{error:?}").to_lowercase().contains("cancel"));
        // The token was dropped, so the single slot is usable again.
        let _again = admission.try_acquire("n", 0).unwrap();
    }

    /// T095: the executor consumes the analyzed prune instead of re-deriving it.
    #[test]
    fn executor_uses_the_prune_from_the_physical_plan() {
        use spacestorage_query::columnar_ir::analyze;
        use spacestorage_query::relational::{BinaryOp, FilterNode, LiteralValue};

        let scan = RelationalNode::Scan(spacestorage_query::relational::ScanNode {
            source: source_user(),
            projection: vec![ColumnRef {
                relation: None,
                name: "id".into(),
                ordinal: 0,
            }],
            alias: None,
        });
        let filter = RelationalNode::Filter(FilterNode {
            input: Box::new(scan),
            predicate: Expr::Binary {
                op: BinaryOp::GtEq,
                left: Box::new(Expr::Column(ColumnRef {
                    relation: None,
                    name: "id".into(),
                    ordinal: 0,
                })),
                right: Box::new(Expr::Literal(LiteralValue::UInt(5))),
            },
        });
        let prune = analyze(&plan(filter.clone()), &descriptor()).unwrap();
        assert_eq!(prune.key_ranges.len(), 1);
        assert_eq!(prune.key_ranges[0].column, 0);
        assert_eq!(prune.projected_columns, vec![0]);

        let descriptor = descriptor();
        let snapshot = ReadSnapshot {
            manifest: Arc::new(ManifestFile {
                version: crate::manifest::MANIFEST_VERSION,
                generation: 1,
                table_id: Uuid::from_u128(1),
                schema_version: 1,
                next_part_seq: 1,
                next_block_seq: 1,
                flushed_lsn: 0,
                parts: Vec::new(),
            }),
            dir: PathBuf::from("/nonexistent"),
        };
        let cancel = CancelToken::new();
        let ctx = empty_ctx(&snapshot, &descriptor, &prune, &cancel);
        let result = execute_plan(&ctx, &plan(filter), None, "n", 1u64 << 20, 1u64 << 30).unwrap();
        assert_eq!(result.rows, 0);
        assert_eq!(ctx.prune.key_ranges.len(), 1);
    }
}
