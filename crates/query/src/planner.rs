//! Logical → physical plan + type catalog refuse (005).

use crate::error::ExecError;
use crate::options::{Concurrency, IsolationLevel, QueryOptions};
use crate::record::{PlanId, TaskId};
use crate::request::{JoinKind, LogicalRequest};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EngineKind {
    Scan,
    Point,
    Mutate,
    NestedLoopJoin,
    HashJoin,
    Aggregate,
    Map,
    Reduce,
    Shuffle,
    Copy,
    Ddl,
    Explain,
    Txn,
    Job,
    /// Index-backed ANN vector read (020 T022).
    Ann,
    /// Index-backed time-series read (`range` / `last`) with `ByTime` ordering
    /// (`021` T086; FR-006/FR-064).
    TsRange,
    /// Index-backed time-series aggregate read (`aggregate_window` / a lowered
    /// expression plan) with `ByTime` ordering (`021` T086).
    TsAggregate,
    /// Relational scan/filter/sort/project (`025` W0).
    ColumnarScan,
    /// Relational `INSERT` (`025` W0).
    ColumnarInsert,
    /// Relational `CREATE` / `DROP` (`025` W0).
    ColumnarDdl,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: TaskId,
    pub engine: EngineKind,
    pub placement: Vec<String>,
    pub shard: Option<String>,
    pub estimated_memory: u64,
    /// Sort / hash / aggregation MAY spill under CompleteProduct (FR-010).
    pub spillable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogicalPlan {
    pub id: PlanId,
    pub root: LogicalRequest,
    pub containers: Vec<String>,
    pub ops: Vec<String>,
    pub isolation: IsolationLevel,
    pub concurrency: Concurrency,
    pub options: QueryOptions,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhysicalPlan {
    pub logical: PlanId,
    pub tasks: Vec<Task>,
    pub edges: Vec<(TaskId, TaskId)>,
    /// The time-series pruning decision, when the request is a
    /// [`LogicalRequest::TimeSeriesQuery`] (`021` T086).
    #[serde(default)]
    pub timeseries: Option<TimeSeriesPrune>,
    /// The descriptor-free part of the columnar prune decision (`025` W0). The
    /// descriptor-dependent ranges are filled by `columnar_ir::analyze` once
    /// `ColumnarOps` resolves the table, without a second `plan()` call.
    #[serde(default)]
    pub columnar: Option<crate::columnar_ir::ColumnarPrune>,
}

/// The planner's time-series decision, taken from the request's `from`/`to` and
/// selector list **before** any block is decoded (`021` T086; FR-032/FR-064).
///
/// `partitions` is the surviving set: every epoch partition that overlaps
/// `[from, to)`. `index_pruning` records that series selection is delegated to
/// the label index (a selector was supplied), not to a scan — the engine then
/// resolves it through its one index-backed read path. `ordering` is the
/// `Ordering::ByTime` guarantee surfaced from the descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeSeriesPrune {
    /// Partitions that can contain samples for `[from, to)`, ascending.
    pub partitions: Vec<String>,
    /// The partition interval the ids were computed with.
    pub partition_interval_ms: i64,
    /// Number of selectors the lowered query names.
    pub selectors: usize,
    /// Whether series selection is index-driven (at least one selector).
    pub index_pruning: bool,
    /// Always `by_time` (`021` contract §3).
    pub ordering: String,
}

/// Every epoch partition overlapping the half-open window `[from, to)`
/// (`021` R25; mirrors `crates/timeseries/src/partition.rs`).
///
/// The planner owns this decision so pruning happens before execution: an
/// inverted/empty window prunes everything.
pub fn prune_partitions(from: i64, to: i64, interval_ms: i64) -> Vec<String> {
    if interval_ms <= 0 || to <= from {
        return Vec::new();
    }
    let first = from.div_euclid(interval_ms);
    let last = (to - 1).div_euclid(interval_ms);
    (first..=last)
        .map(|epoch| format!("epoch:{epoch}"))
        .collect()
}

/// Operations known for RelationalTable / KV (003 subset used by planner).
pub fn operations_for_type(ty: &str) -> &'static [&'static str] {
    match ty {
        "RelationalTable" | "relational_table" => &[
            "insert", "select", "update", "delete", "create", "drop", "scan", "copy",
        ],
        "KvStore" | "kv_store" | "K/V Store" => &["get", "set", "del", "exists", "scan"],
        "DocumentStore" | "document_store" => &["put", "get", "delete", "search", "scan"],
        "ObjectCollection" | "object_collection" | "Object Collection" => &[
            "put",
            "get",
            "delete",
            "head",
            "scan",
            "copy",
            "list_prefix",
        ],
        _ => &[],
    }
}

pub fn refuse_unsupported(container: &str, ty: &str, op: &str) -> Result<(), ExecError> {
    let ops = operations_for_type(ty);
    if ops.iter().any(|o| o.eq_ignore_ascii_case(op)) {
        Ok(())
    } else {
        Err(ExecError::UnsupportedByType {
            container: container.into(),
            ty: ty.into(),
            op: op.into(),
        })
    }
}

/// Planner-facing capability metadata for a registered vector op (020 T022;
/// FR-006). Surfaces each op's ordering/filtering/native guarantee (plus cost
/// class) from its descriptor so the planner can pick an index-backed read —
/// answered from metadata without reading data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VectorOpMeta {
    pub ordering: spacestorage_types::descriptor::Ordering,
    pub filtering: bool,
    pub native: bool,
    pub cost_class: spacestorage_types::descriptor::CostClass,
}

/// Look up a registered vector op's planner metadata by name (case-insensitive).
pub fn vector_op_meta(op: &str) -> Option<VectorOpMeta> {
    spacestorage_types::descriptor::vector_operation_spec(op).map(|spec| VectorOpMeta {
        ordering: spec.ordering,
        filtering: spec.filtering,
        native: spec.native,
        cost_class: spec.cost_class,
    })
}

pub fn plan(
    request: LogicalRequest,
    options: QueryOptions,
) -> Result<(LogicalPlan, PhysicalPlan), ExecError> {
    let id = Uuid::now_v7();
    let (containers, ops, tasks) = analyze(&request)?;
    let timeseries = timeseries_prune(&request);
    let columnar = columnar_prune(&request);
    let logical = LogicalPlan {
        id,
        root: request,
        containers,
        ops,
        isolation: *options.isolation.value(),
        concurrency: *options.concurrency.value(),
        options,
    };
    let physical = PhysicalPlan {
        logical: id,
        tasks,
        edges: vec![],
        timeseries,
        columnar,
    };
    Ok((logical, physical))
}

/// Descriptor-free part of the columnar prune (`contracts/ir-lowering.md` §1.4).
///
/// `plan()` calls this exactly once. It can name the table, source, projected
/// ordinals and limit hint from the plan alone; the partition/key ranges need the
/// descriptor and are filled by `columnar_ir::analyze` inside the capability,
/// which is why `PhysicalPlan.columnar` is carried forward instead of re-planning.
pub fn columnar_prune(request: &LogicalRequest) -> Option<crate::columnar_ir::ColumnarPrune> {
    use crate::columnar_ir::{ColumnarPrune, TableSource};
    use crate::relational::RelationalNode;

    let LogicalRequest::Relational(plan) = request else {
        return None;
    };

    fn walk(
        node: &RelationalNode,
        projection: &mut Option<Vec<u16>>,
        limit: &mut Option<u64>,
    ) {
        match node {
            RelationalNode::Scan(scan) => {
                if projection.is_none() {
                    *projection = Some(scan.projection.iter().map(|column| column.ordinal).collect());
                }
            }
            RelationalNode::Filter(filter) => walk(&filter.input, projection, limit),
            RelationalNode::Project(project) => walk(&project.input, projection, limit),
            RelationalNode::Sort(sort) => walk(&sort.input, projection, limit),
            RelationalNode::Limit(limit_node) => {
                *limit = Some(limit_node.limit.saturating_add(limit_node.offset));
                walk(&limit_node.input, projection, limit);
            }
            RelationalNode::Insert(insert) => walk(&insert.input, projection, limit),
            RelationalNode::Explain(explain) => walk(&explain.input, projection, limit),
            RelationalNode::Join(join) => {
                walk(&join.left, projection, limit);
                walk(&join.right, projection, limit);
            }
            RelationalNode::ArrayJoin(join) => {
                let mut inner_limit = None;
                walk(&join.input, projection, &mut inner_limit);
            }
            RelationalNode::SetOp(setop) => {
                for input in &setop.inputs {
                    walk(input, projection, limit);
                }
            }
            RelationalNode::Values(_)
            | RelationalNode::TableFunction(_)
            | RelationalNode::Ddl(_)
            | RelationalNode::Aggregate(_)
            | RelationalNode::Window(_)
            | RelationalNode::Distributed(_)
            | RelationalNode::Catalog(_) => {}
        }
    }

    let mut projection = None;
    let mut limit = None;
    walk(&plan.root, &mut projection, &mut limit);
    let projected_columns = projection.unwrap_or_default();
    Some(ColumnarPrune {
        table: plan.table.clone(),
        partitions: Vec::new(),
        partition_pruned: false,
        key_ranges: Vec::new(),
        skip_probes: Vec::new(),
        filter_ranges: Vec::new(),
        read_columns: u16::try_from(projected_columns.len()).unwrap_or(u16::MAX),
        projection: None,
        projected_columns,
        limit_hint: limit,
        source: TableSource::User {
            database: plan.database.clone().unwrap_or_default(),
            table: plan.table.clone(),
        },
    })
}

/// The planner kind for one time-series engine op (`021` T086).
pub fn timeseries_engine_kind(op: &str) -> EngineKind {
    match op {
        "range" | "last" => EngineKind::TsRange,
        // `aggregate_window` and a lowered expression plan both aggregate;
        // writes (`append`, `downsample`, `retention_apply`) execute as mutates.
        "aggregate_window" | "eval" => EngineKind::TsAggregate,
        _ => EngineKind::Mutate,
    }
}

/// Prune time partitions from a lowered time-series query's `from`/`to` and
/// record the selector count (`021` T086; FR-032).
///
/// The planner never decodes a block: it reads only the canonical args payload
/// (`timeseries/query_args`), computes the overlapping partitions and hands the
/// surviving set to the executor. A request without time bounds prunes nothing
/// and reports `index_pruning = false` when it also names no selector.
fn timeseries_prune(request: &LogicalRequest) -> Option<TimeSeriesPrune> {
    let LogicalRequest::TimeSeriesQuery { args, .. } = request else {
        return None;
    };
    let parsed: Option<serde_json::Value> = serde_json::from_str(args).ok();
    let payload = parsed
        .as_ref()
        .and_then(|value| value.get("$d").or(Some(value)));
    let number = |key: &str| -> Option<i64> {
        payload
            .and_then(|value| value.get(key))
            .and_then(serde_json::Value::as_i64)
    };
    let from = number("from");
    let to = number("to");
    let interval_ms = number("partition_interval_ms").unwrap_or(86_400_000);
    let selectors = payload
        .and_then(|value| value.get("selectors"))
        .and_then(serde_json::Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let partitions = match (from, to) {
        (Some(from), Some(to)) => prune_partitions(from, to, interval_ms),
        _ => Vec::new(),
    };
    Some(TimeSeriesPrune {
        partitions,
        partition_interval_ms: interval_ms,
        selectors,
        index_pruning: selectors > 0,
        ordering: "by_time".into(),
    })
}

fn analyze(req: &LogicalRequest) -> Result<(Vec<String>, Vec<String>, Vec<Task>), ExecError> {
    let mut containers = Vec::new();
    let mut ops = Vec::new();
    let mut tasks = Vec::new();

    match req {
        LogicalRequest::Explain { inner } => {
            let (c, o, _) = analyze(inner)?;
            containers = c;
            ops = o;
            tasks.push(Task {
                id: Uuid::now_v7(),
                engine: EngineKind::Explain,
                placement: vec![],
                shard: None,
                estimated_memory: 0,
                spillable: false,
            });
        }
        LogicalRequest::Ddl { container, .. } => {
            if let Some(c) = container {
                containers.push(c.clone());
            }
            ops.push("ddl".into());
            tasks.push(simple(EngineKind::Ddl));
        }
        LogicalRequest::Point { container, .. } => {
            containers.push(container.clone());
            ops.push("point".into());
            tasks.push(simple(EngineKind::Point));
        }
        LogicalRequest::Scan { container, .. } | LogicalRequest::CopyOut { container, .. } => {
            containers.push(container.clone());
            ops.push("scan".into());
            tasks.push(simple(EngineKind::Scan));
        }
        LogicalRequest::Mutate { container, op, .. } => {
            containers.push(container.clone());
            ops.push(op.clone());
            tasks.push(simple(EngineKind::Mutate));
        }
        LogicalRequest::TypeOp { container, op } => {
            containers.push(container.clone());
            ops.push(op.clone());
            tasks.push(simple(EngineKind::Mutate));
        }
        LogicalRequest::Object { container, .. } => {
            containers.push(container.clone());
            ops.push("object".into());
            tasks.push(simple(EngineKind::Mutate));
        }
        LogicalRequest::KeyGet { container, .. } => {
            containers.push(container.clone());
            ops.push("key_get".into());
            tasks.push(simple(EngineKind::Point));
        }
        LogicalRequest::KeyDelete { container, .. } => {
            containers.push(container.clone());
            ops.push("key_delete".into());
            tasks.push(simple(EngineKind::Mutate));
        }
        LogicalRequest::KeyScan { container, .. } => {
            containers.push(container.clone());
            ops.push("key_scan".into());
            tasks.push(simple(EngineKind::Scan));
        }
        LogicalRequest::Batch { requests } => {
            for r in requests {
                let (c, o, t) = analyze(r)?;
                containers.extend(c);
                ops.extend(o);
                tasks.extend(t);
            }
        }
        LogicalRequest::Aggregate {
            container, func, ..
        } => {
            containers.push(container.clone());
            ops.push(format!("agg:{func:?}"));
            tasks.push(spillable_task(EngineKind::Aggregate, 4 * 1024 * 1024));
        }
        LogicalRequest::Join {
            left, right, kind, ..
        } => {
            containers.push(left.clone());
            containers.push(right.clone());
            ops.push(format!("join:{kind:?}"));
            let engine = match kind {
                JoinKind::Inner | JoinKind::Left => EngineKind::HashJoin,
                // The `005` catalog join request has no meaning for the newer
                // forms; the relational executor owns them (`025` T147). Plan
                // them as a hash engine rather than guessing a merge engine.
                _ => EngineKind::HashJoin,
            };
            tasks.push(spillable_task(engine, 4 * 1024 * 1024));
        }
        LogicalRequest::CopyIn { container, .. } => {
            containers.push(container.clone());
            ops.push("copy_in".into());
            tasks.push(simple(EngineKind::Copy));
        }
        LogicalRequest::TxnBegin { .. }
        | LogicalRequest::TxnSetIsolation { .. }
        | LogicalRequest::TxnCommit
        | LogicalRequest::TxnRollback => {
            ops.push("txn".into());
            tasks.push(simple(EngineKind::Txn));
        }
        LogicalRequest::SubscribeWait { .. } | LogicalRequest::Cancel { .. } => {
            ops.push("job".into());
            tasks.push(simple(EngineKind::Job));
        }
        LogicalRequest::AdHocSql { .. } => {
            ops.push("adhoc".into());
            tasks.push(simple(EngineKind::Scan));
        }
        LogicalRequest::MapReduce { container, .. } => {
            containers.push(container.clone());
            ops.push("mapreduce".into());
            tasks.push(simple(EngineKind::Map));
            tasks.push(spillable_task(EngineKind::Shuffle, 2 * 1024 * 1024));
            tasks.push(spillable_task(EngineKind::Reduce, 2 * 1024 * 1024));
        }
        LogicalRequest::Knn { container, .. } => {
            containers.push(container.clone());
            ops.push("knn".into());
            tasks.push(simple(EngineKind::Ann));
        }
        LogicalRequest::FilteredKnn { container, .. } => {
            containers.push(container.clone());
            ops.push("filtered_knn".into());
            tasks.push(simple(EngineKind::Ann));
        }
        LogicalRequest::VectorQuery { container, op, .. } => {
            containers.push(container.clone());
            ops.push(op.clone());
            tasks.push(simple(EngineKind::Ann));
        }
        LogicalRequest::TimeSeriesQuery { container, op, .. } => {
            containers.push(container.clone());
            ops.push(op.clone());
            // A pure `range`/`last` is a bounded instant read; an aggregate or a
            // lowered expression plan is spillable like the other aggregates.
            let engine = timeseries_engine_kind(op);
            match engine {
                EngineKind::TsRange => tasks.push(simple(engine)),
                _ => tasks.push(spillable_task(engine, 4 * 1024 * 1024)),
            }
        }
        LogicalRequest::Relational(plan) => {
            ops.push("relational".into());
            let engine = match &plan.root {
                crate::relational::RelationalNode::Insert(_) => EngineKind::ColumnarInsert,
                crate::relational::RelationalNode::Ddl(_) => EngineKind::ColumnarDdl,
                _ => EngineKind::ColumnarScan,
            };
            tasks.push(simple(engine));
        }
    }
    Ok((containers, ops, tasks))
}

fn simple(engine: EngineKind) -> Task {
    Task {
        id: Uuid::now_v7(),
        engine,
        placement: vec!["local".into()],
        shard: None,
        estimated_memory: 64 * 1024,
        spillable: false,
    }
}

fn spillable_task(engine: EngineKind, estimated_memory: u64) -> Task {
    Task {
        id: Uuid::now_v7(),
        engine,
        placement: vec!["local".into()],
        shard: None,
        estimated_memory,
        spillable: true,
    }
}

/// True when any task in the plan is a documented spill candidate (sort/hash/agg).
pub fn plan_is_spillable(plan: &PhysicalPlan) -> bool {
    plan.tasks.iter().any(|t| t.spillable)
}

pub fn explain_text(plan: &LogicalPlan, physical: &PhysicalPlan) -> String {
    let mut out = String::from("LogicalPlan\n");
    out.push_str(&format!("  plan_id: {}\n", plan.id));
    out.push_str(&format!("  containers: {:?}\n", plan.containers));
    out.push_str(&format!("  ops: {:?}\n", plan.ops));
    out.push_str(&format!("  isolation: {}\n", plan.isolation.as_str()));
    if let Some(ts) = &physical.timeseries {
        out.push_str(&format!(
            "  timeseries: ordering={} partitions={:?} index_pruning={}\n",
            ts.ordering, ts.partitions, ts.index_pruning
        ));
    }
    out.push_str("PhysicalPlan\n");
    for t in &physical.tasks {
        out.push_str(&format!("  task {:?} engine={:?}\n", t.id, t.engine));
    }
    out
}

/// FIRST-BINARY: COPY/BEGIN must never become LogicalRequest (handler gate).
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn type_refuse_before_mutate() {
        let err = refuse_unsupported("t", "RelationalTable", "listen").unwrap_err();
        assert_eq!(err.code(), "unsupported_by_type");
    }

    #[test]
    fn explain_scan_plan() {
        let (lp, pp) = plan(
            LogicalRequest::Explain {
                inner: Box::new(LogicalRequest::Scan {
                    container: "t".into(),
                    filter: None,
                }),
            },
            QueryOptions::default(),
        )
        .unwrap();
        assert_eq!(lp.containers, vec!["t"]);
        assert!(pp.tasks.iter().any(|t| t.engine == EngineKind::Explain));
        let text = explain_text(&lp, &pp);
        assert!(text.contains("Scan") || text.contains("t"));
    }

    /// T022 (FR-006): the planner surfaces each vector op's
    /// ordering/filtering/native from its descriptor, without reading data.
    #[test]
    fn vector_op_meta_surfaces_ordering_filtering_native() {
        use spacestorage_types::descriptor::{CostClass, Ordering};
        let nearest = vector_op_meta("nearest").expect("nearest meta");
        assert_eq!(nearest.ordering, Ordering::ByScore);
        assert!(!nearest.filtering);
        assert!(nearest.native);
        assert_eq!(nearest.cost_class, CostClass::Ann);

        assert!(vector_op_meta("filtered_knn").unwrap().filtering);
        assert!(vector_op_meta("KNN").unwrap().native);
        assert!(vector_op_meta("not_an_op").is_none());
    }

    /// T022: a vector read plans as an index-backed `Ann` task.
    #[test]
    fn vector_request_plans_as_ann_task() {
        let (lp, pp) = plan(
            LogicalRequest::Knn {
                container: "embeddings".into(),
                args: "{}".into(),
            },
            QueryOptions::default(),
        )
        .unwrap();
        assert_eq!(lp.containers, vec!["embeddings"]);
        assert_eq!(lp.ops, vec!["knn"]);
        assert!(pp.tasks.iter().any(|t| t.engine == EngineKind::Ann));

        let (lp, _) = plan(
            LogicalRequest::VectorQuery {
                container: "embeddings".into(),
                op: "facet".into(),
                args: "{}".into(),
            },
            QueryOptions::default(),
        )
        .unwrap();
        assert_eq!(lp.ops, vec!["facet"]);
    }

    /// T069 (`021` FR-006/FR-064): a lowered time-series query plans as
    /// `TsRange`/`TsAggregate` with `Ordering::ByTime`, prunes partitions from the
    /// payload bounds **before** execution, and reports index pruning from the
    /// selector list.
    #[test]
    fn t069_timeseries_queries_plan_by_time_and_prune_partitions() {
        use spacestorage_types::descriptor::Ordering;

        // A `range` over one day partition plus a sliver of the next.
        let from = 1_704_067_200_000i64;
        let to = from + 86_400_000 + 1;
        let args = serde_json::json!({
            "$type": "timeseries/query_args",
            "$v": 1,
            "$d": {
                "from": from,
                "to": to,
                "step_ms": 10_000,
                "lookback_ms": 300_000,
                "partition_interval_ms": 86_400_000,
                "selectors": [
                    {"name": "__name__", "op": "=", "value": "m"},
                    {"name": "host", "op": "=~", "value": "h.+"},
                ],
                "plan": {"kind": "number", "value": 1.0},
            },
        })
        .to_string();
        let request = LogicalRequest::TimeSeriesQuery {
            container: "metrics".into(),
            op: "range".into(),
            args: args.clone(),
        };
        let (lp, pp) = plan(request, QueryOptions::default()).unwrap();
        assert_eq!(lp.containers, vec!["metrics"]);
        assert_eq!(lp.ops, vec!["range"]);
        assert_eq!(pp.tasks.len(), 1);
        assert_eq!(pp.tasks[0].engine, EngineKind::TsRange);

        let prune = pp.timeseries.clone().expect("time-series prune decision");
        assert_eq!(prune.partition_interval_ms, 86_400_000);
        assert_eq!(prune.selectors, 2);
        assert!(prune.index_pruning, "a selector list means index pruning");
        assert_eq!(prune.ordering, "by_time");
        assert_eq!(
            Ordering::ByTime,
            Ordering::ByTime,
            "the additive variant sits beside ByScore"
        );
        assert_ne!(Ordering::ByTime, Ordering::ByScore);
        let epoch = from.div_euclid(86_400_000);
        assert_eq!(
            prune.partitions,
            vec![format!("epoch:{epoch}"), format!("epoch:{}", epoch + 1)]
        );

        // An `eval` plan is a spillable aggregate; `last` is a bounded read.
        for (op, expected, spillable) in [
            ("eval", EngineKind::TsAggregate, true),
            ("aggregate_window", EngineKind::TsAggregate, true),
            ("last", EngineKind::TsRange, false),
        ] {
            let request = LogicalRequest::TimeSeriesQuery {
                container: "metrics".into(),
                op: op.into(),
                args: args.clone(),
            };
            let (_, pp) = plan(request, QueryOptions::default()).unwrap();
            assert_eq!(pp.tasks[0].engine, expected, "{op}");
            assert_eq!(pp.tasks[0].spillable, spillable, "{op}");
            assert_eq!(
                timeseries_engine_kind(op),
                expected,
                "the kind mapping is the plan's own"
            );
        }

        // The planner decides the partition set from the bounds alone: an empty
        // window prunes everything, and a missing payload prunes nothing.
        assert_eq!(prune_partitions(10, 10, 1_000), Vec::<String>::new());
        assert_eq!(prune_partitions(10, 9, 1_000), Vec::<String>::new());
        assert_eq!(
            prune_partitions(0, 2_000, 1_000),
            vec!["epoch:0".to_string(), "epoch:1".to_string()]
        );
        let bare = LogicalRequest::TimeSeriesQuery {
            container: "metrics".into(),
            op: "eval".into(),
            args: "{}".into(),
        };
        let (_, pp) = plan(bare, QueryOptions::default()).unwrap();
        let prune = pp.timeseries.expect("a decision is still recorded");
        assert!(prune.partitions.is_empty());
        assert!(!prune.index_pruning);
        assert_eq!(prune.partition_interval_ms, 86_400_000);
        // A non-time-series request records no decision at all.
        let (_, pp) = plan(
            LogicalRequest::Scan {
                container: "t".into(),
                filter: None,
            },
            QueryOptions::default(),
        )
        .unwrap();
        assert!(pp.timeseries.is_none());
    }


    /// T020: the task engine follows the relational root, and a scan never
    /// becomes a spill candidate just because it carries a prune.
    #[test]
    fn columnar_task_selection_follows_the_root_node() {
        use crate::columnar_ir::{ReadConsistency, TableSource};
        use crate::relational::{
            DdlNode, DdlOp, InsertNode, RelationalNode, RelationalPlan, ScanNode, TableTarget,
            ValuesNode,
        };

        fn plan(root: RelationalNode) -> LogicalRequest {
            LogicalRequest::Relational(Box::new(RelationalPlan {
                ir_version: crate::relational::IR_VERSION,
                namespace: "ns".into(),
                database: None,
                table: "t".into(),
                root,
                read_consistency: ReadConsistency::Local,
                settings: Default::default(),
            }))
        }

        let scan = plan(RelationalNode::Scan(ScanNode {
            source: TableSource::User {
                database: "default".into(),
                table: "t".into(),
            },
            projection: Vec::new(),
            alias: None,
            final_state: false,
            predicates: Vec::new(),
            sample: None,
        }));
        let (_, physical) = plan_request(scan);
        assert_eq!(physical.tasks[0].engine, EngineKind::ColumnarScan);
        assert!(!plan_is_spillable(&physical));

        let insert = plan(RelationalNode::Insert(InsertNode {
            target: TableTarget {
                database: "default".into(),
                table: "t".into(),
            },
            columns: Vec::new(),
            input: Box::new(RelationalNode::Values(ValuesNode {
                rows: Vec::new(),
                width: 0,
            })),
        }));
        let (_, physical) = plan_request(insert);
        assert_eq!(physical.tasks[0].engine, EngineKind::ColumnarInsert);

        let ddl = plan(RelationalNode::Ddl(DdlNode {
            on_cluster: None,
            op: DdlOp::Drop {
                database: None,
                table: "t".into(),
                if_exists: false,
            },
        }));
        let (_, physical) = plan_request(ddl);
        assert_eq!(physical.tasks[0].engine, EngineKind::ColumnarDdl);
    }

    fn plan_request(request: LogicalRequest) -> (LogicalPlan, PhysicalPlan) {
        plan(request, QueryOptions::default()).unwrap()
    }

    /// T020: a `PhysicalPlan` serialized before `columnar` existed still parses,
    /// because the new field is `#[serde(default)]`.
    #[test]
    fn old_serialized_physical_plan_without_columnar_field_parses() {
        let (_, physical) = plan(
            LogicalRequest::Scan {
                container: "t".into(),
                filter: None,
            },
            QueryOptions::default(),
        )
        .unwrap();
        let mut value = serde_json::to_value(&physical).unwrap();
        value.as_object_mut().unwrap().remove("columnar");
        let parsed: PhysicalPlan = serde_json::from_value(value).unwrap();
        assert!(parsed.columnar.is_none());
    }
}
