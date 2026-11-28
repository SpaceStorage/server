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
}

/// Operations known for RelationalTable / KV (003 subset used by planner).
pub fn operations_for_type(ty: &str) -> &'static [&'static str] {
    match ty {
        "RelationalTable" | "relational_table" => &[
            "insert", "select", "update", "delete", "create", "drop", "scan", "copy",
        ],
        "KvStore" | "kv_store" | "K/V Store" => &["get", "set", "del", "exists", "scan"],
        "DocumentStore" | "document_store" => &["put", "get", "delete", "search"],
        "ObjectCollection" | "object_collection" | "Object Collection" => &[
            "put", "get", "delete", "head", "scan", "copy", "list_prefix",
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
    };
    Ok((logical, physical))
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
}
