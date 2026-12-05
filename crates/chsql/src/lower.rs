//! Lower a bound statement into the one relational IR
//! (`contracts/ir-lowering.md` §2).
//!
//! `BETWEEN`/`IN` expand to `Binary` nodes here, not in the executor. `ORDER BY`
//! on a non-projected column keeps the key in `Scan.projection` and `Project`,
//! so `Limit → Sort → Project` is structurally executable.

use std::collections::BTreeMap;

use spacestorage_query::columnar_ir::ReadConsistency;
use spacestorage_query::relational::{
    BinaryOp, ColumnRef, DdlNode, DdlOp, Expr, ExplainKind, ExplainNode, FilterNode, InsertNode,
    LimitNode, LiteralValue, ProjectNode, Projection, RelationalNode, RelationalPlan, ScanNode,
    SortKey, SortNode, TableTarget, UnaryOp, ValuesNode, IR_VERSION,
};

use crate::ast::Format;
use crate::sema::{
    BoundExpr, BoundKind, BoundOrder, BoundProjection, BoundSelect, BoundStatement,
};

pub fn lower(bound: BoundStatement) -> RelationalPlan {
    let BoundStatement {
        kind,
        table,
        referenced_columns,
        format: _,
        namespace,
        database,
    } = bound;

    let (root, settings, read_consistency) = match kind {
        BoundKind::CreateTable { info, if_not_exists } => (
            RelationalNode::Ddl(DdlNode {
                op: DdlOp::Create { info, if_not_exists },
            }),
            BTreeMap::new(),
            ReadConsistency::Local,
        ),
        BoundKind::DropTable {
            database,
            table,
            if_exists,
        } => (
            RelationalNode::Ddl(DdlNode {
                op: DdlOp::Drop {
                    database: if database.is_empty() {
                        None
                    } else {
                        Some(database)
                    },
                    table,
                    if_exists,
                },
            }),
            BTreeMap::new(),
            ReadConsistency::Local,
        ),
        BoundKind::Insert {
            columns,
            values,
            select,
        } => {
            let target = TableTarget {
                database: table.database.clone(),
                table: table.name.clone(),
            };
            let column_refs: Vec<ColumnRef> = columns
                .iter()
                .map(|ordinal| column_ref(&table, *ordinal))
                .collect();
            let input = match (values, select) {
                (Some(rows), _) => {
                    let width = rows.first().map(Vec::len).unwrap_or(column_refs.len());
                    RelationalNode::Values(ValuesNode {
                        rows: rows
                            .into_iter()
                            .map(|row| row.into_iter().map(|expr| lower_expr(&table, expr)).collect())
                            .collect(),
                        width,
                    })
                }
                (None, Some(select)) => select_node(&table, *select, &referenced_columns),
                (None, None) => RelationalNode::Values(ValuesNode {
                    rows: Vec::new(),
                    width: column_refs.len(),
                }),
            };
            (
                RelationalNode::Insert(InsertNode {
                    target,
                    columns: column_refs,
                    input: Box::new(input),
                }),
                BTreeMap::new(),
                ReadConsistency::Local,
            )
        }
        BoundKind::Select(select) => {
            let settings = select.settings.clone();
            let read_consistency = read_consistency(&settings);
            let node = select_node(&table, select, &referenced_columns);
            (node, settings, read_consistency)
        }
        BoundKind::Explain(inner) => {
            let inner = lower(*inner);
            let settings = inner.settings.clone();
            let read_consistency = inner.read_consistency;
            (
                RelationalNode::Explain(ExplainNode {
                    input: Box::new(inner.root),
                    kind: ExplainKind::Plan,
                }),
                settings,
                read_consistency,
            )
        }
    };

    RelationalPlan {
        ir_version: IR_VERSION,
        namespace,
        database: if database.is_empty() {
            None
        } else {
            Some(database)
        },
        table: table.name.clone(),
        root,
        read_consistency,
        settings,
    }
}

fn select_node(
    table: &spacestorage_query::columnar_ir::ColumnarTableInfo,
    select: BoundSelect,
    referenced_columns: &[u16],
) -> RelationalNode {
    let scan = RelationalNode::Scan(ScanNode {
        source: table.source.clone(),
        projection: if select.wildcard {
            Vec::new()
        } else {
            referenced_columns
                .iter()
                .map(|ordinal| column_ref(table, *ordinal))
                .collect()
        },
        alias: None,
    });

    let mut node = match select.filter {
        Some(predicate) => RelationalNode::Filter(FilterNode {
            input: Box::new(scan),
            predicate: lower_expr(table, predicate),
        }),
        None => scan,
    };

    let mut items: Vec<Projection> = select
        .projection
        .into_iter()
        .map(|projected| projection_for(table, projected))
        .collect();
    for order in &select.order {
        if !items
            .iter()
            .any(|item| matches!(&item.expr, Expr::Column(column) if column.ordinal == order.ordinal))
        {
            items.push(Projection {
                expr: Expr::Column(column_ref(table, order.ordinal)),
                alias: None,
            });
        }
    }
    node = RelationalNode::Project(ProjectNode {
        input: Box::new(node),
        items: items.clone(),
    });

    if !select.order.is_empty() {
        // `Project` renumbers columns to their SELECT positions. A sort key
        // still carries the table ordinal, so map it to the position of that
        // ordinal in the projection; otherwise `SELECT s, id ORDER BY id`
        // would sort by `s`.
        let keys: Vec<SortKey> = select
            .order
            .into_iter()
            .map(|order: BoundOrder| {
                let position = items
                    .iter()
                    .position(|item| {
                        matches!(&item.expr, Expr::Column(column) if column.ordinal == order.ordinal)
                    })
                    .expect("ORDER BY column is part of the projection");
                let mut column = column_ref(table, order.ordinal);
                column.ordinal = u16::try_from(position).unwrap_or(u16::MAX);
                SortKey {
                    expr: Expr::Column(column),
                    descending: order.descending,
                }
            })
            .collect();
        node = RelationalNode::Sort(SortNode {
            input: Box::new(node),
            keys,
        });
    }

    if let Some(limit) = select.limit {
        node = RelationalNode::Limit(LimitNode {
            input: Box::new(node),
            limit,
            offset: select.offset,
        });
    }
    node
}

fn projection_for(
    table: &spacestorage_query::columnar_ir::ColumnarTableInfo,
    projected: BoundProjection,
) -> Projection {
    Projection {
        expr: Expr::Column(column_ref(table, projected.ordinal)),
        alias: projected.alias,
    }
}

fn lower_expr(
    table: &spacestorage_query::columnar_ir::ColumnarTableInfo,
    expr: BoundExpr,
) -> Expr {
    match expr {
        BoundExpr::Column(ordinal) => Expr::Column(column_ref(table, ordinal)),
        BoundExpr::Literal(value) => Expr::Literal(value),
        BoundExpr::Unary { op, expr } => Expr::Unary {
            op: match op {
                crate::ast::UnaryOp::Neg => UnaryOp::Neg,
                crate::ast::UnaryOp::Not => UnaryOp::Not,
            },
            expr: Box::new(lower_expr(table, *expr)),
        },
        BoundExpr::Binary { op, left, right } => Expr::Binary {
            op: lower_binary(op),
            left: Box::new(lower_expr(table, *left)),
            right: Box::new(lower_expr(table, *right)),
        },
        BoundExpr::Between {
            expr,
            low,
            high,
            negated,
        } => {
            let subject = lower_expr(table, *expr);
            let low = lower_expr(table, *low);
            let high = lower_expr(table, *high);
            let range = Expr::Binary {
                op: BinaryOp::And,
                left: Box::new(Expr::Binary {
                    op: BinaryOp::GtEq,
                    left: Box::new(subject.clone()),
                    right: Box::new(low),
                }),
                right: Box::new(Expr::Binary {
                    op: BinaryOp::LtEq,
                    left: Box::new(subject),
                    right: Box::new(high),
                }),
            };
            if negated {
                Expr::Unary {
                    op: UnaryOp::Not,
                    expr: Box::new(range),
                }
            } else {
                range
            }
        }
        BoundExpr::InList {
            expr,
            list,
            negated,
        } => {
            let subject = lower_expr(table, *expr);
            let mut terms = list.into_iter().map(|item| Expr::Binary {
                op: BinaryOp::Eq,
                left: Box::new(subject.clone()),
                right: Box::new(lower_expr(table, item)),
            });
            let all = terms.next().map(|first| {
                terms.fold(first, |acc, next| Expr::Binary {
                    op: BinaryOp::Or,
                    left: Box::new(acc),
                    right: Box::new(next),
                })
            });
            let all = all.unwrap_or(Expr::Literal(LiteralValue::Int(0)));
            if negated {
                Expr::Unary {
                    op: UnaryOp::Not,
                    expr: Box::new(all),
                }
            } else {
                all
            }
        }
    }
}

fn lower_binary(op: crate::ast::BinaryOp) -> BinaryOp {
    match op {
        crate::ast::BinaryOp::Add => BinaryOp::Add,
        crate::ast::BinaryOp::Sub => BinaryOp::Sub,
        crate::ast::BinaryOp::Mul => BinaryOp::Mul,
        crate::ast::BinaryOp::Div => BinaryOp::Div,
        crate::ast::BinaryOp::Mod => BinaryOp::Mod,
        crate::ast::BinaryOp::Eq => BinaryOp::Eq,
        crate::ast::BinaryOp::NotEq => BinaryOp::NotEq,
        crate::ast::BinaryOp::Lt => BinaryOp::Lt,
        crate::ast::BinaryOp::LtEq => BinaryOp::LtEq,
        crate::ast::BinaryOp::Gt => BinaryOp::Gt,
        crate::ast::BinaryOp::GtEq => BinaryOp::GtEq,
        crate::ast::BinaryOp::And => BinaryOp::And,
        crate::ast::BinaryOp::Or => BinaryOp::Or,
    }
}

fn column_ref(
    table: &spacestorage_query::columnar_ir::ColumnarTableInfo,
    ordinal: u16,
) -> ColumnRef {
    let name = table
        .columns
        .iter()
        .find(|column| column.ordinal == ordinal)
        .map(|column| column.name.clone())
        .unwrap_or_default();
    ColumnRef {
        relation: None,
        name,
        ordinal,
    }
}

fn read_consistency(settings: &BTreeMap<String, String>) -> ReadConsistency {
    match settings
        .get("spacestorage_read_consistency")
        .map(String::as_str)
    {
        Some("quorum") => ReadConsistency::Quorum,
        Some("current_replica") => ReadConsistency::CurrentReplica,
        _ => ReadConsistency::Local,
    }
}

/// The wire `FORMAT` value is carried outside the IR; this helper documents the
/// mapping for callers that build `ColumnarExec.protocol_format`.
pub fn output_format_name(format: Format) -> &'static str {
    format.as_str()
}

/// Declared-only nodes are refused `48` by the parser before lowering today;
/// this function is the shared naming used when a later wave constructs one.
pub fn unimplemented_node(name: &str) -> crate::refusal::ClickHouseError {
    crate::refusal::ClickHouseError::new(
        crate::refusal::NOT_IMPLEMENTED,
        format!("relational:{name} is not implemented"),
    )
}

// `SystemTable` is re-exported so a lowering test can construct a system scan
// without importing from `query` directly.
pub use spacestorage_query::columnar_ir::SystemTable;
