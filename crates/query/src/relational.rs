//! The one relational IR (`025` additive surface over the `005` planner).
//!
//! Pure data: no handles, no closures, no live catalog. Every node is
//! serializable so an old plan can be inspected and a new field can be added
//! with `#[serde(default)]`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::columnar_ir::ReadConsistency;
use crate::request::JoinKind;

pub const IR_VERSION: u16 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RelationalPlan {
    pub ir_version: u16,
    pub namespace: String,
    pub database: Option<String>,
    pub table: String,
    pub root: RelationalNode,
    pub read_consistency: ReadConsistency,
    #[serde(default)]
    pub settings: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RelationalNode {
    Scan(ScanNode),
    Values(ValuesNode),
    Filter(FilterNode),
    Project(ProjectNode),
    Sort(SortNode),
    Limit(LimitNode),
    Insert(InsertNode),
    Ddl(DdlNode),
    Explain(ExplainNode),
    /// Declared at W0, refused `48` by lowering until a later wave implements it.
    Join(JoinNode),
    Aggregate(AggregateNode),
    Window(WindowNode),
    SetOp(SetOpNode),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScanNode {
    pub source: TableSource,
    /// Empty means every column.
    #[serde(default)]
    pub projection: Vec<ColumnRef>,
    pub alias: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ValuesNode {
    pub rows: Vec<Vec<Expr>>,
    pub width: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FilterNode {
    pub input: Box<RelationalNode>,
    pub predicate: Expr,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProjectNode {
    pub input: Box<RelationalNode>,
    pub items: Vec<Projection>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SortNode {
    pub input: Box<RelationalNode>,
    pub keys: Vec<SortKey>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LimitNode {
    pub input: Box<RelationalNode>,
    pub limit: u64,
    pub offset: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InsertNode {
    pub target: TableTarget,
    pub columns: Vec<ColumnRef>,
    pub input: Box<RelationalNode>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DdlNode {
    pub op: DdlOp,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum DdlOp {
    Create {
        info: crate::columnar_ir::ColumnarTableInfo,
        #[serde(default)]
        if_not_exists: bool,
    },
    Drop {
        database: Option<String>,
        table: String,
        if_exists: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExplainNode {
    pub input: Box<RelationalNode>,
    pub kind: ExplainKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExplainKind {
    Ast,
    Syntax,
    Plan,
    Pipeline,
    Estimate,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JoinNode {
    pub left: Box<RelationalNode>,
    pub right: Box<RelationalNode>,
    pub kind: JoinKind,
    pub on: Vec<(ColumnRef, ColumnRef)>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AggregateNode {
    pub input: Box<RelationalNode>,
    pub group_by: Vec<Expr>,
    pub aggregates: Vec<AggregateCall>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AggregateCall {
    pub function: String,
    pub argument: Option<Expr>,
    pub alias: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowNode {
    pub input: Box<RelationalNode>,
    pub spec: WindowSpec,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowSpec {
    pub partition_by: Vec<Expr>,
    pub order_by: Vec<SortKey>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetOpNode {
    pub op: SetOpKind,
    pub inputs: Vec<RelationalNode>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SetOpKind {
    Union,
    UnionAll,
    Intersect,
    Except,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Expr {
    Column(ColumnRef),
    Literal(LiteralValue),
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    Binary {
        op: BinaryOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Between {
        expr: Box<Expr>,
        low: Box<Expr>,
        high: Box<Expr>,
        negated: bool,
    },
    InList {
        expr: Box<Expr>,
        list: Vec<Expr>,
        negated: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnaryOp {
    Neg,
    Not,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    And,
    Or,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnRef {
    pub relation: Option<String>,
    pub name: String,
    pub ordinal: u16,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum LiteralValue {
    UInt(u64),
    Int(i64),
    Float(f64),
    String(String),
    /// Already zero-padded to the declared length.
    FixedString(Vec<u8>),
    /// Days since 1970-01-01.
    Date(i32),
    /// Seconds since the Unix epoch, UTC.
    DateTime(i64),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Projection {
    pub expr: Expr,
    pub alias: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SortKey {
    pub expr: Expr,
    pub descending: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableTarget {
    pub database: String,
    pub table: String,
}

// `TableSource` and `ReadConsistency` live in `columnar_ir` so the pruning types
// can name them without a second definition; re-export keeps the contract's
// item list in one place.
pub use crate::columnar_ir::{PartitionSpec, SystemTable, TableSource};

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> RelationalPlan {
        RelationalPlan {
            ir_version: IR_VERSION,
            namespace: "default".into(),
            database: Some("default".into()),
            table: "events".into(),
            root: RelationalNode::Project(ProjectNode {
                input: Box::new(RelationalNode::Scan(ScanNode {
                    source: TableSource::User {
                        database: "default".into(),
                        table: "events".into(),
                    },
                    projection: vec![ColumnRef {
                        relation: None,
                        name: "d".into(),
                        ordinal: 0,
                    }],
                    alias: None,
                })),
                items: vec![Projection {
                    expr: Expr::Column(ColumnRef {
                        relation: None,
                        name: "d".into(),
                        ordinal: 0,
                    }),
                    alias: None,
                }],
            }),
            read_consistency: ReadConsistency::Local,
            settings: BTreeMap::new(),
        }
    }

    /// T018: the plan is pure data — serde round-trips and the type is
    /// `Send + Sync + 'static` with no handle inside.
    #[test]
    fn relational_plan_is_pure_data_and_round_trips() {
        fn assert_send_sync_static<T: Send + Sync + 'static>() {}
        assert_send_sync_static::<RelationalPlan>();
        assert_send_sync_static::<RelationalNode>();

        let plan = plan();
        let json = serde_json::to_string(&plan).unwrap();
        let back: RelationalPlan = serde_json::from_str(&json).unwrap();
        assert_eq!(back, plan);
        assert_eq!(back.ir_version, 1);
        assert!(json.contains("\"ir_version\":1"));
    }
}
