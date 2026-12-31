//! Relational read path over columnar parts (T088–T095).
//!
//! The executor consumes the `ColumnarPrune` produced by
//! `spacestorage_query::columnar_ir::analyze`; it never re-derives pruning.

pub mod aggregate;
pub mod array_join;
pub mod ddl;
pub mod explain;
pub mod filter;
pub mod functions;
pub mod insert;
pub mod join;
pub mod limit;
pub mod project;
pub mod scan;
pub mod setop;
pub mod sort;
pub mod table_function;
pub mod window;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use spacestorage_query::admission::{AdmissionController, AdmissionToken};
use spacestorage_query::capability::{ColumnarResult, ColumnMeta, EncodedColumn};

use spacestorage_query::columnar_ir::{ColumnarPrune, ColumnarTableInfo};
use spacestorage_query::relational::{Expr, LiteralValue, RelationalNode, RelationalPlan};
use spacestorage_query::{CancelToken, ExecError};
use spacestorage_types::ValueDomain;

use crate::error::ColumnarError;
use crate::manifest::ManifestFile;
use crate::plain::encode_column_data;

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
    /// `T149`: one value vector per window call, aligned with `rows`. A
    /// `WindowNode` fills this; `WindowRef(i)` resolves against it.
    pub windows: BTreeMap<u16, Vec<spacestorage_query::relational::LiteralValue>>,
    pub rows: usize,
    pub counters: ScanCounters,
    /// Per-statement context for `now()`/`today()`/info functions.
    pub env: crate::exec::functions::EvalEnv,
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
        | LiteralValue::DateTime(_)
        | LiteralValue::UInt128(_)
        | LiteralValue::Int128(_)
        | LiteralValue::UInt256(_)
        | LiteralValue::Int256(_)
        | LiteralValue::Float32(_)
        | LiteralValue::Bool(_)
        | LiteralValue::Uuid(_)
        | LiteralValue::Ipv4(_)
        | LiteralValue::Ipv6(_)
        | LiteralValue::Date32(_)
        | LiteralValue::DateTime64 { .. }
        | LiteralValue::Decimal(_)
        | LiteralValue::Enum { .. }
        | LiteralValue::Null => 0,
        LiteralValue::Point(_)
        | LiteralValue::Ring(_)
        | LiteralValue::Polygon(_)
        | LiteralValue::MultiPolygon(_) => 32,
        LiteralValue::Array(items) => {
            8 + items.iter().map(literal_bytes).sum::<u64>()
        }
        LiteralValue::Tuple(items) => {
            8 + items.iter().map(literal_bytes).sum::<u64>()
        }
        LiteralValue::Map(pairs) => 8 + pairs
            .iter()
            .map(|(key, value)| literal_bytes(key) + literal_bytes(value))
            .sum::<u64>(),
        LiteralValue::Json(value) => {
            serde_json::to_vec(value).map(|bytes| bytes.len() as u64).unwrap_or(16)
        }
        LiteralValue::Variant { type_name, value }
        | LiteralValue::Dynamic { type_name, value } => {
            type_name.len() as u64 + literal_bytes(value)
        }
        LiteralValue::AggregateState {
            function, values, ..
        } => {
            function.len() as u64
                + 8
                + values.iter().map(literal_bytes).sum::<u64>()
        }
        LiteralValue::Bson(bytes) => bytes.len() as u64,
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
    /// `T158`: live `system.processes.memory_usage` probe. Updated on every
    /// charge so a concurrent `system.processes` scan reports the real buffer.
    progress: Option<Arc<AtomicU64>>,
}

impl ResultBudget {
    pub fn new(token: Option<AdmissionToken>, max: u64) -> Self {
        Self {
            token,
            charged: 0,
            max,
            progress: None,
        }
    }

    /// A budget that also publishes its live charge to a process probe.
    pub fn new_with_progress(
        token: Option<AdmissionToken>,
        max: u64,
        progress: Option<Arc<AtomicU64>>,
    ) -> Self {
        Self {
            token,
            charged: 0,
            max,
            progress,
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
        if let Some(progress) = &self.progress {
            progress.store(next, Ordering::Relaxed);
        }
        Ok(())
    }
}

/// One pinned manifest generation plus the directory its parts live in.
#[derive(Debug, Clone)]
pub struct ReadSnapshot {
    pub manifest: Arc<ManifestFile>,
    pub dir: PathBuf,
    /// `025` W7 `T219`: the table's part cipher, when the table is encrypted.
    /// `None` means a cleartext table; an encrypted part read without a cipher
    /// refuses by name instead of returning plaintext.
    pub cipher: Option<crate::part::crypto::SharedPartCipher>,
}

/// One resolved scan source (`T147`/`T148`/`T150`).
///
/// A joined or set-operated plan reads several tables. Each source carries the
/// descriptor, pinned manifest, prune and (for `system.*`) live rows a `Scan`
/// node needs, so the executor never resolves a table name mid-plan.
pub struct ReadSource<'a> {
    pub source: spacestorage_query::columnar_ir::TableSource,
    pub alias: Option<String>,
    pub snapshot: &'a ReadSnapshot,
    pub descriptor: &'a ColumnarTableInfo,
    pub prune: &'a ColumnarPrune,
    pub system: Option<&'a crate::system::RowSet>,
    /// `T157`: live in-memory rows for `Memory`/`Set`/`Join`/`Buffer`.
    pub inline: Option<&'a DataSet>,
}

/// Owned counterpart of [`ReadSource`], used while the engine resolves every
/// `Scan` before entering the blocking pool.
#[derive(Debug, Clone)]
pub struct ReadSourceOwned {
    pub source: spacestorage_query::columnar_ir::TableSource,
    pub alias: Option<String>,
    pub snapshot: ReadSnapshot,
    pub descriptor: ColumnarTableInfo,
    pub prune: ColumnarPrune,
    pub system: Option<crate::system::RowSet>,
    /// `T157`: live in-memory rows served as an inline source.
    pub inline: Option<Arc<DataSet>>,
}

/// Everything a stage needs. The prune comes from `analyze`, never re-derived.
///
/// The primary fields describe the statement's first table. `sources` is the
/// per-scan resolution used once a plan has more than one `Scan`; the primary
/// fields stay populated for the single-source path and for the stages that
/// only need the statement's snapshot/cancel token.
pub struct ReadContext<'a> {
    pub snapshot: &'a ReadSnapshot,
    pub descriptor: &'a ColumnarTableInfo,
    pub prune: &'a ColumnarPrune,
    pub cancel: &'a CancelToken,
    /// Live rows for a `TableSource::System` descriptor. `None` means the
    /// engine has no source for it, which is a refusal, never an empty success.
    pub system: Option<&'a crate::system::RowSet>,
    /// Every resolved `Scan` source. Empty means "the primary fields are the
    /// only source", which is the W1 single-source plan.
    pub sources: &'a [ReadSource<'a>],
    /// `T147`: the declared build-side budget for a join. Crossing it refuses
    /// `241` naming `join_build`; joins never grow an unbounded hash table.
    pub join_max_bytes: u64,
    /// `T158`: live `system.processes.memory_usage` probe for this statement.
    /// `None` for callers that do not publish a process row.
    pub progress: Option<Arc<AtomicU64>>,
    /// `T157`: live in-memory rows, served before any parts are scanned.
    pub inline: Option<&'a DataSet>,
    /// `T172`: the effective statement settings. `None` means the documented
    /// defaults; the safe table-function row cap is read from here.
    pub settings: Option<&'a BTreeMap<String, String>>,
    /// `025` W5: the loaded dictionary snapshot for this statement. `None` means
    /// the caller did not wire one; a `dictGet` then refuses by name.
    pub dictionaries: Option<Arc<crate::dictionary::DictionarySnapshot>>,
}

impl<'a> ReadContext<'a> {
    /// Resolve a `Scan` to its pinned source. A plan with no `sources` uses the
    /// primary descriptor, preserving the W1 single-source path.
    pub(crate) fn source_for(
        &'a self,
        scan: &spacestorage_query::relational::ScanNode,
    ) -> Result<&'a ReadSource<'a>, ColumnarError> {
        if self.sources.is_empty() {
            return Err(ColumnarError::bad_argument(
                "scan_source",
                "the plan has no multi-source resolution",
            ));
        }
        let matches = |source: &ReadSource<'_>| {
            source.source == scan.source && source.alias.as_deref() == scan.alias.as_deref()
        };
        self.sources
            .iter()
            .find(|source| matches(source))
            .or_else(|| self.sources.iter().find(|source| source.source == scan.source))
            .ok_or_else(|| {
                ColumnarError::bad_argument(
                    "scan_source",
                    format!("no resolved source for {:?}", scan.source),
                )
            })
    }

    /// A context narrowed to one resolved source, for `scan::scan`.
    pub(crate) fn narrow(&'a self, source: &'a ReadSource<'a>) -> ReadContext<'a> {
        ReadContext {
            snapshot: source.snapshot,
            descriptor: source.descriptor,
            prune: source.prune,
            cancel: self.cancel,
            system: source.system,
            sources: &[],
            join_max_bytes: 0,
            progress: None,
            inline: source.inline,
            dictionaries: self.dictionaries.clone(),
            settings: self.settings,
        }
    }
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
    let mut budget = ResultBudget::new_with_progress(
        token,
        result_max_bytes,
        ctx.progress.clone(),
    );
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

    let root = resolve_subqueries(ctx, &plan.root, sort_max_bytes, &mut budget)?;
    let (mut data, mut schema, mut keys, projected) =
        run(ctx, &root, &needed, stop_after, sort_max_bytes, &mut budget)?;
    // `FR-CH-240/241/256`: the documented result-row cap refuses by name
    // instead of silently truncating. The row data is already bounded by the
    // read-result budget above, so this check never materializes an unbounded
    // result before refusing.
    if let Some(limit) = spacestorage_query::clickhouse_settings::max_result_rows(&plan.settings) {
        if data.rows as u64 > limit {
            return Err(
                ColumnarError::quota("max_result_rows", data.rows as u64, limit).into(),
            );
        }
    }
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
            let encoded = encode_column_data(&meta.domain, &values[start..end])?;
            columns.push(EncodedColumn {
                ordinal: position as u16,
                domain: meta.domain.clone(),
                plain: encoded.plain,
                nulls: encoded.nulls,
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
                domain: meta.domain.clone(),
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
    let mut budget = ResultBudget::new_with_progress(None, result_max_bytes, ctx.progress.clone());
    let root = resolve_subqueries(ctx, &plan.root, sort_max_bytes, &mut budget)?;
    let (data, _, _, _) =
        run(ctx, &root, &needed, stop_after, sort_max_bytes, &mut budget)?;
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
        RelationalNode::Distributed(_) => {
            // `025` W4: a coordinator must be executed by the distributed
            // executor (which owns the async fabric), never by the local read
            // path. This arm is a guard, not a fallback.
            return Err(ColumnarError::not_implemented(
                "distributed_local",
                "a Distributed coordinator must run through the distributed executor",
            ));
        }
        RelationalNode::Scan(scan) => {
            let projection: Vec<u16> = if ctx.sources.is_empty() {
                if scan.projection.is_empty() {
                    ctx.descriptor
                        .columns
                        .iter()
                        .map(|column| column.ordinal)
                        .collect()
                } else {
                    scan.projection
                        .iter()
                        .map(|column| column.ordinal)
                        .collect()
                }
            } else {
                // A joined/set-operated plan concatenates whole source
                // descriptors, so every position is stable.
                let source = ctx.source_for(scan)?;
                source
                    .descriptor
                    .columns
                    .iter()
                    .map(|column| column.ordinal)
                    .collect()
            };
            let (data, descriptor) = if ctx.sources.is_empty() {
                (scan::scan(ctx, &projection, stop_after, budget)?, ctx.descriptor)
            } else {
                let source = ctx.source_for(scan)?;
                let narrowed = ctx.narrow(source);
                (
                    scan::scan(&narrowed, &projection, None, budget)?,
                    source.descriptor,
                )
            };
            let mut data = data;
            apply_scan_transforms(ctx, &mut data, scan, descriptor, sort_max_bytes)?;
            let mut schema = Vec::with_capacity(projection.len());
            for ordinal in &projection {
                let definition = descriptor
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
                    domain: definition.domain.clone(),
                    nullable: definition.nullable,
                });
            }
            Ok((data, schema, projection, false))
        }
        RelationalNode::TableFunction(function) => {
            let (data, schema, keys, _) = table_function::apply(ctx, function)?;
            Ok((data, schema, keys, true))
        }
        RelationalNode::Filter(filter) => {
            let (mut data, schema, keys, projected) =
                run(ctx, &filter.input, needed, stop_after, sort_max_bytes, budget)?;
            filter::apply(&mut data, &filter.predicate)?;
            Ok((data, schema, keys, projected))
        }
        RelationalNode::ArrayJoin(join) => {
            let (data, schema, keys, _) =
                run(ctx, &join.input, needed, stop_after, sort_max_bytes, budget)?;
            let (data, schema, keys) = array_join::apply(data, schema, keys, join)?;
            Ok((data, schema, keys, true))
        }
        RelationalNode::Project(project) => {
            let (data, schema, keys, _) =
                run(ctx, &project.input, needed, stop_after, sort_max_bytes, budget)?;
            let (data, schema) = project::apply_with_schema(data, &project.items, &schema, &keys)?;
            let keys: Vec<u16> = (0..project.items.len() as u16).collect();
            Ok((data, schema, keys, true))
        }
        RelationalNode::Sort(sort) => {
            let (mut data, schema, keys, projected) =
                run(ctx, &sort.input, needed, stop_after, sort_max_bytes, budget)?;
            let limit = sort
                .limit
                .map(|limit| usize::try_from(limit).unwrap_or(usize::MAX));
            let offset = usize::try_from(sort.offset).unwrap_or(usize::MAX);
            sort::apply(
                ctx,
                &mut data,
                &sort.keys,
                limit,
                offset,
                sort.with_ties,
                sort_max_bytes,
            )?;
            Ok((data, schema, keys, projected))
        }
        RelationalNode::Limit(limit) => {
            let (mut data, schema, keys, projected) =
                run(ctx, &limit.input, needed, stop_after, sort_max_bytes, budget)?;
            limit::apply(&mut data, limit.limit, limit.offset)?;
            Ok((data, schema, keys, projected))
        }
        RelationalNode::Join(join) => {
            let (left, left_schema, left_keys, _) =
                run(ctx, &join.left, needed, stop_after, sort_max_bytes, budget)?;
            let (right, right_schema, right_keys, _) =
                run(ctx, &join.right, needed, stop_after, sort_max_bytes, budget)?;
            let (data, schema, keys) = join::apply(
                ctx,
                join,
                left,
                left_schema,
                left_keys,
                right,
                right_schema,
                right_keys,
            )?;
            Ok((data, schema, keys, true))
        }
        RelationalNode::Aggregate(aggregate) => {
            let (data, schema, _, _) =
                run(ctx, &aggregate.input, needed, stop_after, sort_max_bytes, budget)?;
            // A single-source plan keeps the real descriptor (and its original
            // ordinals); a joined/set-operated input is position-stable and
            // needs the schema-derived descriptor instead.
            let (data, schema) = if ctx.sources.is_empty() {
                aggregate::apply(ctx, data, aggregate, sort_max_bytes)?
            } else {
                aggregate::apply_with_schema(ctx, data, aggregate, &schema, sort_max_bytes)?
            };
            let keys: Vec<u16> = (0..aggregate.outputs.len() as u16).collect();
            Ok((data, schema, keys, true))
        }
        RelationalNode::Window(window) => {
            let (data, _, _, _) =
                run(ctx, &window.input, needed, stop_after, sort_max_bytes, budget)?;
            let (data, schema) = window::apply(ctx, data, window, sort_max_bytes)?;
            let keys: Vec<u16> = (0..window.outputs.len() as u16).collect();
            Ok((data, schema, keys, true))
        }
        RelationalNode::SetOp(setop) => {
            let mut arms = Vec::with_capacity(setop.inputs.len());
            for input in &setop.inputs {
                let (data, schema, _, _) =
                    run(ctx, input, needed, stop_after, sort_max_bytes, budget)?;
                arms.push(setop::Arm { data, schema });
            }
            let (data, schema) = setop::apply(setop, arms)?;
            let keys: Vec<u16> = (0..schema.len() as u16).collect();
            Ok((data, schema, keys, true))
        }
        RelationalNode::Catalog(catalog) => {
            // The front end computed every row from live catalog state; the
            // executor encodes exactly these rows, in column order, and never
            // synthesizes a catalog row of its own.
            let width = catalog.columns.len();
            let rows = catalog.rows.len();
            let mut data = DataSet::default();
            for (position, (_, domain)) in catalog.columns.iter().enumerate() {
                data.domains.insert(position, domain.clone());
                let mut values = Vec::with_capacity(rows);
                for row in &catalog.rows {
                    let value = row.get(position).cloned().ok_or_else(|| {
                        ColumnarError::bad_argument(
                            "catalog_row",
                            format!("row width {} is narrower than {width}", row.len()),
                        )
                    })?;
                    budget.charge(literal_bytes(&value))?;
                    values.push(value);
                }
                data.columns.insert(position as u16, values);
            }
            data.rows = rows;
            let schema: Vec<ColumnMeta> = catalog
                .columns
                .iter()
                .map(|(name, domain)| ColumnMeta {
                    name: name.clone(),
                    domain: domain.clone(),
                    nullable: false,
                })
                .collect();
            let keys: Vec<u16> = (0..schema.len() as u16).collect();
            Ok((data, schema, keys, true))
        }
        RelationalNode::Values(values) => {
            let row_count = values.rows.len();
            let mut data = DataSet::default();
            data.rows = row_count;
            let mut schema = Vec::with_capacity(values.width);
            let mut keys = Vec::with_capacity(values.width);
            for column in 0..values.width {
                let ordinal = u16::try_from(column)
                    .map_err(|_| ColumnarError::bad_argument("values", "too many columns"))?;
                let mut column_values = Vec::with_capacity(row_count);
                for row in &values.rows {
                    let expr = row.get(column).ok_or_else(|| {
                        ColumnarError::bad_argument("values", "row is too narrow")
                    })?;
                    column_values.push(crate::exec::insert::constant_value(expr)?);
                }
                let domain = column_values
                    .first()
                    .map(LiteralValue::domain)
                    .unwrap_or(ValueDomain::Uint8);
                data.columns.insert(ordinal, column_values.clone());
                data.domains.insert(column, domain.clone());
                schema.push(ColumnMeta {
                    name: format!("column{}", column + 1),
                    domain,
                    nullable: false,
                });
                keys.push(ordinal);
            }
            Ok((data, schema, keys, false))
        }
        RelationalNode::Ddl(_) => Err(ColumnarError::not_implemented(
            "relational:ddl",
            "DDL goes through the DDL path",
        )),
        RelationalNode::Insert(_) => Err(ColumnarError::not_implemented(
            "relational:insert",
            "INSERT goes through the insert path",
        )),
        RelationalNode::Explain(explain) => {
            use spacestorage_query::relational::ExplainKind;
            match explain.kind {
                ExplainKind::Ast | ExplainKind::Syntax => {
                    let text = if explain.kind == ExplainKind::Ast {
                        explain.ast.clone().unwrap_or_default()
                    } else {
                        explain.syntax.clone().unwrap_or_default()
                    };
                    Ok((explain::text_result(&text), explain::schema(), vec![0], true))
                }
                _ => {
                    // `PLAN`/`PIPELINE`/`ESTIMATE` report the executed physical
                    // plan and the real profile. DDL/INSERT are described without
                    // executing, so an `EXPLAIN` never has side effects.
                    let (counters, rows) = match explain.input.as_ref() {
                        RelationalNode::Ddl(_) | RelationalNode::Insert(_) => {
                            (ScanCounters::default(), 0)
                        }
                        _ => {
                            let (data, _, _, _) = run(
                                ctx,
                                &explain.input,
                                needed,
                                stop_after,
                                sort_max_bytes,
                                budget,
                            )?;
                            (data.counters, data.rows as u64)
                        }
                    };
                    let text = explain::render(
                        &explain.input,
                        explain.kind,
                        counters,
                        rows,
                        ctx.prune.projection.as_ref(),
                    );
                    Ok((explain::text_result(&text), explain::schema(), vec![0], true))
                }
            }
        }
    }
}

/// `FINAL`, `SAMPLE` and optimizer-pushed predicates, applied after decode in
/// that order so the pushed form equals a `Filter` above the scan.
fn apply_scan_transforms(
    ctx: &ReadContext<'_>,
    data: &mut DataSet,
    scan: &spacestorage_query::relational::ScanNode,
    descriptor: &ColumnarTableInfo,
    sort_max_bytes: u64,
) -> Result<(), ColumnarError> {
    if scan.final_state {
        let keys: Vec<spacestorage_query::relational::SortKey> = descriptor
            .order_by
            .iter()
            .filter_map(|name| {
                descriptor
                    .columns
                    .iter()
                    .find(|column| &column.name == name)
                    .map(|column| spacestorage_query::relational::SortKey {
                        expr: Expr::Column(spacestorage_query::relational::ColumnRef {
                            relation: None,
                            name: column.name.clone(),
                            ordinal: column.ordinal,
                        }),
                        descending: false,
                    })
            })
            .collect();
        if !keys.is_empty() {
            sort::apply(ctx, data, &keys, None, 0, false, sort_max_bytes)?;
        }
        crate::semantics::finalize_engine(data, descriptor)?;
    }
    if let Some(sample) = &scan.sample {
        apply_sample(data, sample);
    }
    if !scan.predicates.is_empty() {
        let mut predicate = scan.predicates[0].clone();
        for next in &scan.predicates[1..] {
            predicate = Expr::Binary {
                op: spacestorage_query::relational::BinaryOp::And,
                left: Box::new(predicate),
                right: Box::new(next.clone()),
            };
        }
        filter::apply(data, &predicate)?;
    }
    Ok(())
}

/// Deterministic FNV-1a-64 hash sample. `threshold == u64::MAX` means the whole
/// table (`SAMPLE 1`); every other fraction keeps rows whose hash is below it.
fn apply_sample(data: &mut DataSet, sample: &spacestorage_query::relational::SampleSpec) {
    if sample.threshold == u64::MAX {
        return;
    }
    let Some(values) = data.columns.get(&sample.column.ordinal).cloned() else {
        return;
    };
    let keep: Vec<usize> = values
        .iter()
        .enumerate()
        .filter(|(_, value)| sample_hash(value) < sample.threshold)
        .map(|(row, _)| row)
        .collect();
    data.select_rows(&keep);
}

fn sample_hash(value: &LiteralValue) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let bytes: Vec<u8> = match value {
        LiteralValue::UInt(value) => value.to_le_bytes().to_vec(),
        LiteralValue::Int(value) => value.to_le_bytes().to_vec(),
        LiteralValue::Float(value) => value.to_bits().to_le_bytes().to_vec(),
        LiteralValue::String(value) => value.as_bytes().to_vec(),
        LiteralValue::FixedString(value) => value.clone(),
        LiteralValue::Date(value) => value.to_le_bytes().to_vec(),
        LiteralValue::DateTime(value) => value.to_le_bytes().to_vec(),
        other => other.canonical_key(),
    };
    let mut hash = OFFSET;
    for byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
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
        RelationalNode::ArrayJoin(join) => {
            for item in &join.items {
                collect_expr(&item.expr, out);
            }
            collect_needed(&join.input, out);
        }
        RelationalNode::Project(project) => {
            for item in &project.items {
                collect_expr(&item.expr, out);
            }
            collect_needed(&project.input, out);
        }
        RelationalNode::Sort(sort) => {
            // Sort keys are evaluated over the projection (plain SELECT) or the
            // aggregate output; their ordinals are output positions, never
            // source columns. The input already names every needed column.
            collect_needed(&sort.input, out);
        }
        RelationalNode::Limit(limit) => collect_needed(&limit.input, out),
        RelationalNode::Insert(insert) => collect_needed(&insert.input, out),
        RelationalNode::Explain(explain) => collect_needed(&explain.input, out),
        RelationalNode::Aggregate(aggregate) => {
            for expr in &aggregate.group_by {
                collect_expr(expr, out);
            }
            for call in &aggregate.aggregates {
                for expr in &call.args {
                    collect_expr(expr, out);
                }
            }
            for output in &aggregate.outputs {
                collect_expr(&output.expr, out);
            }
            if let Some(having) = &aggregate.having {
                collect_expr(having, out);
            }
            collect_needed(&aggregate.input, out);
        }
        RelationalNode::Ddl(_)
        | RelationalNode::Join(_)
        | RelationalNode::Window(_)
        | RelationalNode::SetOp(_)
        | RelationalNode::Distributed(_)
        | RelationalNode::Catalog(_)
        | RelationalNode::TableFunction(_) => {}
    }
}

fn collect_expr(expr: &Expr, out: &mut BTreeSet<u16>) {
    match expr {
        Expr::Column(column) => {
            out.insert(column.ordinal);
        }
        Expr::Literal(_) | Expr::GroupKey(_) | Expr::AggregateRef(_) | Expr::WindowRef(_) => {}
        Expr::ScalarSubquery(_) | Expr::Exists { .. } => {}
        Expr::Unary { expr, .. } => collect_expr(expr, out),
        Expr::Cast { expr, .. } => collect_expr(expr, out),
        Expr::Call { args, .. } => {
            for arg in args {
                collect_expr(arg, out);
            }
        }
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

/// Evaluate every uncorrelated scalar/`EXISTS` subquery once and substitute its
/// value into the plan (`T148`). A correlated subquery never reaches the
/// executor: `sema` refuses it by name.
fn resolve_subqueries(
    ctx: &ReadContext<'_>,
    node: &RelationalNode,
    sort_max_bytes: u64,
    budget: &mut ResultBudget,
) -> Result<RelationalNode, ColumnarError> {
    let mut node = node.clone();
    match &mut node {
        RelationalNode::Scan(_)
        | RelationalNode::Ddl(_)
        | RelationalNode::Catalog(_)
        | RelationalNode::TableFunction(_) => {}
        RelationalNode::Values(values) => {
            for row in &mut values.rows {
                for expr in row {
                    *expr = resolve_expr(ctx, expr, sort_max_bytes, budget)?;
                }
            }
        }
        RelationalNode::Filter(filter) => {
            filter.input = Box::new(resolve_subqueries(
                ctx,
                &filter.input,
                sort_max_bytes,
                budget,
            )?);
            filter.predicate = resolve_expr(ctx, &filter.predicate, sort_max_bytes, budget)?;
        }
        RelationalNode::ArrayJoin(join) => {
            join.input = Box::new(resolve_subqueries(
                ctx,
                &join.input,
                sort_max_bytes,
                budget,
            )?);
            for item in &mut join.items {
                item.expr = resolve_expr(ctx, &item.expr, sort_max_bytes, budget)?;
            }
        }
        RelationalNode::Project(project) => {
            project.input = Box::new(resolve_subqueries(
                ctx,
                &project.input,
                sort_max_bytes,
                budget,
            )?);
            for item in &mut project.items {
                item.expr = resolve_expr(ctx, &item.expr, sort_max_bytes, budget)?;
            }
        }
        RelationalNode::Sort(sort) => {
            sort.input = Box::new(resolve_subqueries(
                ctx,
                &sort.input,
                sort_max_bytes,
                budget,
            )?);
            for key in &mut sort.keys {
                key.expr = resolve_expr(ctx, &key.expr, sort_max_bytes, budget)?;
            }
        }
        RelationalNode::Limit(limit) => {
            limit.input = Box::new(resolve_subqueries(
                ctx,
                &limit.input,
                sort_max_bytes,
                budget,
            )?);
        }
        RelationalNode::Insert(insert) => {
            insert.input = Box::new(resolve_subqueries(
                ctx,
                &insert.input,
                sort_max_bytes,
                budget,
            )?);
        }
        RelationalNode::Explain(explain) => {
            explain.input = Box::new(resolve_subqueries(
                ctx,
                &explain.input,
                sort_max_bytes,
                budget,
            )?);
        }
        RelationalNode::Join(join) => {
            join.left = Box::new(resolve_subqueries(
                ctx,
                &join.left,
                sort_max_bytes,
                budget,
            )?);
            join.right = Box::new(resolve_subqueries(
                ctx,
                &join.right,
                sort_max_bytes,
                budget,
            )?);
            if let Some(residual) = &join.residual {
                join.residual = Some(resolve_expr(ctx, residual, sort_max_bytes, budget)?);
            }
        }
        RelationalNode::Aggregate(aggregate) => {
            aggregate.input = Box::new(resolve_subqueries(
                ctx,
                &aggregate.input,
                sort_max_bytes,
                budget,
            )?);
            for expr in &mut aggregate.group_by {
                *expr = resolve_expr(ctx, expr, sort_max_bytes, budget)?;
            }
            for call in &mut aggregate.aggregates {
                for arg in &mut call.args {
                    *arg = resolve_expr(ctx, arg, sort_max_bytes, budget)?;
                }
            }
            for output in &mut aggregate.outputs {
                output.expr = resolve_expr(ctx, &output.expr, sort_max_bytes, budget)?;
            }
            if let Some(having) = &aggregate.having {
                aggregate.having = Some(resolve_expr(ctx, having, sort_max_bytes, budget)?);
            }
        }
        RelationalNode::Window(_) => {}
        RelationalNode::Distributed(_) => {}
        RelationalNode::SetOp(setop) => {
            for input in &mut setop.inputs {
                *input = resolve_subqueries(ctx, input, sort_max_bytes, budget)?;
            }
        }
    }
    Ok(node)
}

fn resolve_expr(
    ctx: &ReadContext<'_>,
    expr: &Expr,
    sort_max_bytes: u64,
    budget: &mut ResultBudget,
) -> Result<Expr, ColumnarError> {
    Ok(match expr {
        Expr::ScalarSubquery(inner) => {
            let inner = resolve_subqueries(ctx, inner, sort_max_bytes, budget)?;
            let (data, schema, keys, _) = run(ctx, &inner, &[], None, sort_max_bytes, budget)?;
            if data.rows > 1 {
                return Err(ColumnarError::bad_argument(
                    "scalar_subquery",
                    format!("scalar subquery returned {} rows, expected at most one", data.rows),
                ));
            }
            let domain = schema.first().map(|meta| meta.domain.clone());
            if data.rows == 0 {
                Expr::Literal(
                    domain
                        .map(join::default_value)
                        .unwrap_or(LiteralValue::UInt(0)),
                )
            } else {
                let key = *keys.first().ok_or_else(|| {
                    ColumnarError::bad_argument("scalar_subquery", "the subquery has no column")
                })?;
                let value = data
                    .columns
                    .get(&key)
                    .and_then(|column| column.first())
                    .cloned()
                    .ok_or_else(|| {
                        ColumnarError::bad_argument(
                            "scalar_subquery",
                            "the subquery value is missing",
                        )
                    })?;
                Expr::Literal(value)
            }
        }
        Expr::Exists { subquery, negated } => {
            let inner = resolve_subqueries(ctx, subquery, sort_max_bytes, budget)?;
            let (data, _, _, _) = run(ctx, &inner, &[], None, sort_max_bytes, budget)?;
            let exists = data.rows > 0;
            Expr::Literal(LiteralValue::UInt(u64::from(exists != *negated)))
        }
        Expr::Unary { op, expr } => Expr::Unary {
            op: *op,
            expr: Box::new(resolve_expr(ctx, expr, sort_max_bytes, budget)?),
        },
        Expr::Cast {
            expr,
            domain,
            mode,
        } => Expr::Cast {
            expr: Box::new(resolve_expr(ctx, expr, sort_max_bytes, budget)?),
            domain: domain.clone(),
            mode: *mode,
        },
        Expr::Binary { op, left, right } => Expr::Binary {
            op: *op,
            left: Box::new(resolve_expr(ctx, left, sort_max_bytes, budget)?),
            right: Box::new(resolve_expr(ctx, right, sort_max_bytes, budget)?),
        },
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => Expr::Between {
            expr: Box::new(resolve_expr(ctx, expr, sort_max_bytes, budget)?),
            low: Box::new(resolve_expr(ctx, low, sort_max_bytes, budget)?),
            high: Box::new(resolve_expr(ctx, high, sort_max_bytes, budget)?),
            negated: *negated,
        },
        Expr::InList {
            expr,
            list,
            negated,
        } => Expr::InList {
            expr: Box::new(resolve_expr(ctx, expr, sort_max_bytes, budget)?),
            list: list
                .iter()
                .map(|item| resolve_expr(ctx, item, sort_max_bytes, budget))
                .collect::<Result<Vec<_>, _>>()?,
            negated: *negated,
        },
        Expr::Call {
            function,
            args,
            domain,
        } => Expr::Call {
            function: function.clone(),
            args: args
                .iter()
                .map(|arg| resolve_expr(ctx, arg, sort_max_bytes, budget))
                .collect::<Result<Vec<_>, _>>()?,
            domain: domain.clone(),
        },
        Expr::Column(_)
        | Expr::Literal(_)
        | Expr::GroupKey(_)
        | Expr::AggregateRef(_)
        | Expr::WindowRef(_) => expr.clone(),
    })
}

fn has_filter(node: &RelationalNode) -> bool {
    match node {
        RelationalNode::Filter(_) => true,
        RelationalNode::Scan(scan) => {
            scan.final_state || scan.sample.is_some() || !scan.predicates.is_empty()
        }
        RelationalNode::Limit(limit) => has_filter(&limit.input),
        RelationalNode::Sort(sort) => has_filter(&sort.input),
        RelationalNode::Project(project) => has_filter(&project.input),
        RelationalNode::Explain(explain) => has_filter(&explain.input),
        RelationalNode::Join(join) => has_filter(&join.left) || has_filter(&join.right),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_query::admission::AdmissionLimits;
    use spacestorage_query::relational::ColumnRef;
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
                codec: None,
            }],
            order_by: vec!["id".into()],
            primary_key: vec!["id".into()],
            partition_by: spacestorage_query::columnar_ir::PartitionSpec::None,
            schema_version: 1,
            index_granularity: 2,
            settings: BTreeMap::new(),
            create_query: String::new(),
            sample_by: None,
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
            sources: &[],
            join_max_bytes: 0,
            progress: None,
            inline: None,
            dictionaries: None,
            settings: None,
        }
    }

    /// T149: a window node executes over the real read path (an empty table is
    /// still a real scan), and its output is the projected window column.
    #[test]
    fn exec_runs_a_window_over_the_scan() {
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
            cipher: None,
        };
        let descriptor = descriptor();
        let prune = ColumnarPrune {
            table: "t".into(),
            partitions: Vec::new(),
            partition_pruned: false,
            key_ranges: Vec::new(),
            skip_probes: Vec::new(),
            filter_ranges: Vec::new(),
            projected_columns: vec![0],
            limit_hint: None,
            read_columns: 1,
            projection: None,
            source: source_user(),
        };
        let cancel = CancelToken::new();
        let ctx = empty_ctx(&snapshot, &descriptor, &prune, &cancel);
        let node = RelationalNode::Window(spacestorage_query::relational::WindowNode {
            input: Box::new(RelationalNode::Scan(
                spacestorage_query::relational::ScanNode {
                    source: source_user(),
                    projection: vec![ColumnRef {
                        relation: None,
                        name: "id".into(),
                        ordinal: 0,
                    }],
                    alias: None,
                    final_state: false,
                    predicates: Vec::new(),
                    sample: None,
                },
            )),
            calls: vec![spacestorage_query::relational::WindowCall {
                function: "row_number".into(),
                args: Vec::new(),
                partition_by: Vec::new(),
                order_by: vec![spacestorage_query::relational::SortKey {
                    expr: Expr::Column(ColumnRef {
                        relation: None,
                        name: "id".into(),
                        ordinal: 0,
                    }),
                    descending: false,
                }],
                frame: spacestorage_query::relational::WindowFrame {
                    kind: spacestorage_query::relational::FrameKind::Range,
                    start: spacestorage_query::relational::FrameBound::UnboundedPreceding,
                    end: spacestorage_query::relational::FrameBound::CurrentRow,
                },
            }],
            outputs: vec![spacestorage_query::relational::Projection {
                expr: Expr::WindowRef(0),
                alias: Some("rn".into()),
            }],
        });
        let result =
            execute_plan(&ctx, &plan(node), None, "n", 1u64 << 20, 1u64 << 30).unwrap();
        assert_eq!(result.schema[0].name, "rn");
        assert_eq!(result.rows, 0);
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
            cipher: None,
        };
        let descriptor = descriptor();
        let prune = ColumnarPrune {
            table: "t".into(),
            partitions: Vec::new(),
            partition_pruned: false,
            key_ranges: Vec::new(),
            skip_probes: Vec::new(),
            filter_ranges: Vec::new(),
            projected_columns: vec![0],
            limit_hint: None,
            read_columns: 1,
            projection: None,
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
            final_state: false,
            predicates: Vec::new(),
            sample: None,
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
            final_state: false,
            predicates: Vec::new(),
            sample: None,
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
            cipher: None,
        };
        let cancel = CancelToken::new();
        let ctx = empty_ctx(&snapshot, &descriptor, &prune, &cancel);
        let result = execute_plan(&ctx, &plan(filter), None, "n", 1u64 << 20, 1u64 << 30).unwrap();
        assert_eq!(result.rows, 0);
        assert_eq!(ctx.prune.key_ranges.len(), 1);
    }
}
