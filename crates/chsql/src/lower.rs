//! Lower a bound statement into the one relational IR
//! (`contracts/ir-lowering.md` §2).
//!
//! `BETWEEN`/`IN` expand to `Binary` nodes here, not in the executor. `ORDER BY`
//! on a non-projected column keeps the key in `Scan.projection` and `Project`,
//! so `Limit → Sort → Project` is structurally executable.

use std::collections::BTreeMap;

use spacestorage_query::columnar_ir::{ReadConsistency, TableSource};
use spacestorage_query::relational::{
    AggregateCall, AggregateNode, ArrayJoinItem, ArrayJoinNode, BinaryOp, CatalogNode,
    CatalogStatement, ColumnRef, DdlNode, DdlOp, Expr, ExplainKind, ExplainNode, FilterNode,
    FrameBound, FrameKind, GroupSets, InsertNode, JoinNode, LimitNode, LiteralValue, ProjectNode,
    Projection, RelationalNode, RelationalPlan, SampleSpec, ScanNode, SetOpKind, SetOpNode,
    SortKey, SortNode, TableFunctionNode, TableTarget, UnaryOp, ValuesNode, WindowCall, WindowFrame,
    WindowNode,
    IR_VERSION,
};

use crate::ast::{Format, ProjectionAction};
use crate::sema::{
    BoundArrayJoin, BoundExpr, BoundJoin, BoundKind, BoundOrder, BoundOutput, BoundSelect,
    BoundSource, BoundStatement, CatalogOutput,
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
                on_cluster: None,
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
                on_cluster: None,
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
        BoundKind::TruncateTable {
            database,
            table,
            if_exists,
        } => (
            RelationalNode::Ddl(DdlNode {
                on_cluster: None,
                op: DdlOp::Truncate {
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
        BoundKind::Alter {
            table: alter_table,
            commands,
        } => {
            use crate::sema::BoundAlterCommand;
            use spacestorage_query::relational::{AlterOp, ProjectionOp};
            let ops = commands
                .into_iter()
                .map(|command| match command {
                    BoundAlterCommand::Update {
                        assignments,
                        partition,
                        predicate,
                    } => AlterOp::Update {
                        assignments: assignments
                            .into_iter()
                            .map(|(ordinal, expr)| {
                                (column_ref(&alter_table, ordinal), lower_expr(&alter_table, expr))
                            })
                            .collect(),
                        partition,
                        predicate: predicate.map(|expr| lower_expr(&alter_table, expr)),
                    },
                    BoundAlterCommand::Delete {
                        partition,
                        predicate,
                    } => AlterOp::Delete {
                        partition,
                        predicate: lower_expr(&alter_table, predicate),
                    },
                    BoundAlterCommand::MaterializeTtl => AlterOp::MaterializeTtl,
                    BoundAlterCommand::MovePartition {
                        partition,
                        destination,
                    } => AlterOp::MovePartition {
                        partition: partition_ref(&partition),
                        destination: match destination {
                            crate::sema::BoundPartitionDestination::Table(info) => {
                                spacestorage_query::relational::PartitionDestination::Table(info)
                            }
                        },
                    },
                    BoundAlterCommand::DetachPartition { partition } => AlterOp::DetachPartition {
                        partition: partition_ref(&partition),
                    },
                    BoundAlterCommand::DropPartition { partition } => AlterOp::DropPartition {
                        partition: partition_ref(&partition),
                    },
                    BoundAlterCommand::AttachPartition { partition } => AlterOp::AttachPartition {
                        partition: partition_ref(&partition),
                    },
                    BoundAlterCommand::ReplacePartition { partition, source } => {
                        AlterOp::ReplacePartition {
                            partition: partition_ref(&partition),
                            source,
                        }
                    }
                    BoundAlterCommand::FetchPartition { partition, source } => {
                        AlterOp::FetchPartition {
                            partition: partition_ref(&partition),
                            source,
                        }
                    }
                    BoundAlterCommand::ModifyColumn {
                        column,
                        from,
                        to,
                        codec_to,
                        ..
                    } => AlterOp::ModifyColumn {
                        column: column_ref(&alter_table, column),
                        from,
                        to,
                        codec: codec_to,
                    },
                    BoundAlterCommand::Projection { action, name, def } => AlterOp::Projection {
                        action: match action {
                            ProjectionAction::Add => ProjectionOp::Add,
                            ProjectionAction::Drop => ProjectionOp::Drop,
                            ProjectionAction::Materialize => ProjectionOp::Materialize,
                            ProjectionAction::Clear => ProjectionOp::Clear,
                        },
                        name,
                        def,
                    },
                })
                .collect();
            (
                RelationalNode::Ddl(DdlNode {
                    on_cluster: None,
                    op: DdlOp::Alter {
                        info: alter_table,
                        commands: ops,
                    },
                }),
                BTreeMap::new(),
                ReadConsistency::Local,
            )
        }
        BoundKind::RenameTable { pairs } => {
            use spacestorage_query::relational::RenameTableOp;
            let pairs = pairs
                .into_iter()
                .map(|pair| RenameTableOp {
                    from: table_identity(&pair.from),
                    to: spacestorage_query::relational::TableIdentity {
                        database: pair.to_database,
                        table: pair.to_table,
                        // A rename keeps the durable object id.
                        table_id: pair.from.table_id,
                    },
                })
                .collect();
            (
                RelationalNode::Ddl(DdlNode {
                    on_cluster: None,
                    op: DdlOp::RenameTables { pairs },
                }),
                BTreeMap::new(),
                ReadConsistency::Local,
            )
        }
        BoundKind::ExchangeTables { first, second } => (
            RelationalNode::Ddl(DdlNode {
                on_cluster: None,
                op: DdlOp::ExchangeTables {
                    first: table_identity(&first),
                    second: table_identity(&second),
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
                (None, Some(select)) => {
                    // The SELECT may read a table other than the insert target,
                    // so its own descriptor owns the Scan and column names.
                    let source_table = select.table.clone();
                    select_node(&source_table, *select, &referenced_columns)
                }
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
        BoundKind::Explain {
            kind,
            inner,
            ast,
            syntax,
        } => {
            let inner = lower(*inner);
            let settings = inner.settings.clone();
            let read_consistency = inner.read_consistency;
            (
                RelationalNode::Explain(ExplainNode {
                    input: Box::new(inner.root),
                    kind: match kind {
                        crate::ast::ExplainKind::Ast => ExplainKind::Ast,
                        crate::ast::ExplainKind::Syntax => ExplainKind::Syntax,
                        crate::ast::ExplainKind::Plan => ExplainKind::Plan,
                        crate::ast::ExplainKind::Pipeline => ExplainKind::Pipeline,
                        crate::ast::ExplainKind::Estimate => ExplainKind::Estimate,
                    },
                    ast: Some(ast),
                    syntax: Some(syntax),
                }),
                settings,
                read_consistency,
            )
        }
        BoundKind::Catalog { output } => {
            let CatalogOutput {
                statement,
                columns,
                rows,
            } = output;
            // `SHOW SETTINGS` is a real scan of `system.settings`, so filters,
            // projection and the result limit act on it exactly as on any table.
            let node = match statement {
                CatalogStatement::ShowSettings => RelationalNode::Scan(ScanNode {
                    source: TableSource::System(SystemTable::Settings),
                    projection: Vec::new(),
                    alias: None,
                    final_state: false,
                    predicates: Vec::new(),
                    sample: None,
                }),
                other => RelationalNode::Catalog(CatalogNode {
                    statement: other,
                    columns,
                    rows,
                }),
            };
            (node, BTreeMap::new(), ReadConsistency::Local)
        }
        BoundKind::Set { settings } => (
            RelationalNode::Values(ValuesNode {
                rows: Vec::new(),
                width: 0,
            }),
            settings,
            ReadConsistency::Local,
        ),
        BoundKind::CreateView {
            info,
            if_not_exists,
            or_replace,
        } => (
            RelationalNode::Ddl(DdlNode {
                on_cluster: None,
                op: DdlOp::CreateView {
                    info,
                    if_not_exists,
                    or_replace,
                },
            }),
            BTreeMap::new(),
            ReadConsistency::Local,
        ),
        BoundKind::CreateMaterializedView {
            mut info,
            source,
            target,
            select,
            if_not_exists,
            or_replace,
        } => {
            let select_table = select.table.clone();
            let referenced = select.referenced_columns(&select_table);
            let node = select_node(&select_table, *select, &referenced);
            let plan_json = serde_json::to_string(&node).unwrap_or_default();
            info.settings.insert(
                spacestorage_query::columnar_ir::MV_PLAN_KEY.into(),
                plan_json,
            );
            (
                RelationalNode::Ddl(DdlNode {
                    on_cluster: None,
                    op: DdlOp::CreateMaterializedView {
                        info,
                        source,
                        target,
                        select: Box::new(node),
                        if_not_exists,
                        or_replace,
                    },
                }),
                BTreeMap::new(),
                ReadConsistency::Local,
            )
        }
        BoundKind::CreateDictionary { info, if_not_exists } => (
            RelationalNode::Ddl(DdlNode {
                on_cluster: None,
                op: DdlOp::CreateDictionary { info, if_not_exists },
            }),
            BTreeMap::new(),
            ReadConsistency::Local,
        ),
        BoundKind::ReloadDictionary { database, table } => (
            RelationalNode::Ddl(DdlNode {
                on_cluster: None,
                op: DdlOp::ReloadDictionary {
                    database: if database.is_empty() {
                        None
                    } else {
                        Some(database)
                    },
                    table,
                },
            }),
            BTreeMap::new(),
            ReadConsistency::Local,
        ),
        BoundKind::CreateIndex {
            table,
            name,
            column,
            index_type,
            granularity,
            if_not_exists,
        } => (
            RelationalNode::Ddl(DdlNode {
                on_cluster: None,
                op: DdlOp::CreateIndex {
                    database: if table.database.is_empty() {
                        None
                    } else {
                        Some(table.database)
                    },
                    table: table.name,
                    name,
                    column,
                    index_type,
                    granularity,
                    if_not_exists,
                },
            }),
            BTreeMap::new(),
            ReadConsistency::Local,
        ),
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
    if select.source.is_none()
        && select.joins.is_empty()
        && select.semi_joins.is_empty()
        && select.array_join.is_none()
        && select.set_ops.is_empty()
        && select.table.columns.is_empty()
        && select.table.name.is_empty()
    {
        let input = RelationalNode::Values(ValuesNode {
            rows: vec![vec![]],
            width: 0,
        });
        return finish_select(table.clone(), select, input);
    }
    if has_multi_sources(&select) {
        return multi_select_node(select);
    }
    single_select_node(table, select, referenced_columns)
}

/// A plan needs the multi-source path when it reads more than one relation: a
/// join (explicit or a decorrelated `IN`), a set operation, or a derived
/// table/CTE in `FROM`.
fn has_multi_sources(select: &BoundSelect) -> bool {
    select
        .source
        .as_ref()
        .map(|source| source.query.is_some() || source.function.is_some())
        .unwrap_or(false)
        || !select.joins.is_empty()
        || !select.semi_joins.is_empty()
        || select.array_join.is_some()
        || !select.set_ops.is_empty()
}

fn single_select_node(
    table: &spacestorage_query::columnar_ir::ColumnarTableInfo,
    select: BoundSelect,
    referenced_columns: &[u16],
) -> RelationalNode {
    let scan = scan_node(
        table,
        select.wildcard,
        referenced_columns,
        select.final_state,
        select.sample,
    );

    let mut node = scan;
    if let Some(predicate) = select.prewhere.clone() {
        node = RelationalNode::Filter(FilterNode {
            input: Box::new(node),
            predicate: lower_expr(table, predicate),
        });
    }
    if let Some(predicate) = select.filter.clone() {
        node = RelationalNode::Filter(FilterNode {
            input: Box::new(node),
            predicate: lower_expr(table, predicate),
        });
    }

    if select.is_aggregate() {
        aggregate_node(table, select, node)
    } else if !select.windows.is_empty() {
        window_node(table, select, node)
    } else {
        plain_select(table, select, node)
    }
}

/// The single-table scan, carrying `FINAL` and `SAMPLE` (`FR-CH-118/119`).
fn scan_node(
    table: &spacestorage_query::columnar_ir::ColumnarTableInfo,
    wildcard: bool,
    referenced_columns: &[u16],
    final_state: bool,
    sample: Option<f64>,
) -> RelationalNode {
    let sample = sample.and_then(|fraction| {
        let key = table.sample_by.as_ref()?;
        let ordinal = table
            .columns
            .iter()
            .find(|column| &column.name == key)
            .map(|column| column.ordinal)?;
        let threshold = if fraction >= 1.0 {
            u64::MAX
        } else {
            (fraction.max(0.0) * 18_446_744_073_709_551_616.0) as u64
        };
        Some(SampleSpec {
            column: column_ref(table, ordinal),
            threshold,
        })
    });
    RelationalNode::Scan(ScanNode {
        source: table.source.clone(),
        projection: if wildcard {
            Vec::new()
        } else {
            referenced_columns
                .iter()
                .map(|ordinal| column_ref(table, *ordinal))
                .collect()
        },
        alias: None,
        final_state,
        predicates: Vec::new(),
        sample,
    })
}

/// Lower a select that reads more than one relation. Positions after a join are
/// the concatenation of the left and right outputs, which is exactly what the
/// executor keys its joined `DataSet` by.
fn multi_select_node(mut select: BoundSelect) -> RelationalNode {
    let table = select.table.clone();
    let set_ops = std::mem::take(&mut select.set_ops);
    let source = select.source.take();
    let mut node = match source {
        Some(source) => bound_source_node(source),
        // `source` is always present on the multi binder path; the fallback
        // keeps a hand-built plan honest instead of panicking.
        None => RelationalNode::Scan(ScanNode {
            source: table.source.clone(),
            projection: Vec::new(),
            alias: None,
            final_state: false,
            predicates: Vec::new(),
            sample: None,
        }),
    };

    let joins: Vec<BoundJoin> = std::mem::take(&mut select.joins)
        .into_iter()
        .chain(std::mem::take(&mut select.semi_joins))
        .collect();
    for join in joins {
        node = join_node(&table, node, join);
    }

    if let Some(predicate) = select.prewhere.take() {
        node = RelationalNode::Filter(FilterNode {
            input: Box::new(node),
            predicate: lower_expr(&table, predicate),
        });
    }
    if let Some(join) = select.array_join.take() {
        node = array_join_node(&table, node, join);
    }
    if let Some(predicate) = select.filter.take() {
        node = RelationalNode::Filter(FilterNode {
            input: Box::new(node),
            predicate: lower_expr(&table, predicate),
        });
    }

    if set_ops.is_empty() {
        return finish_select(table, select, node);
    }

    // `ORDER BY`/`LIMIT` follow the whole set operation, so the first arm is
    // lowered without them and they are applied to the combined output.
    let projection = select.projection.clone();
    let outer_order = std::mem::take(&mut select.order);
    let outer_limit = select.limit.take();
    let outer_offset = std::mem::replace(&mut select.offset, 0);
    let outer_ties = std::mem::replace(&mut select.with_ties, false);

    let mut accumulated = finish_select(table, select, node);
    for arm in set_ops {
        let arm_select = *arm.select;
        let arm_table = arm_select.table.clone();
        let arm_node = select_node(&arm_table, arm_select, &[]);
        accumulated = RelationalNode::SetOp(SetOpNode {
            op: set_op_kind(arm.kind),
            inputs: vec![accumulated, arm_node],
        });
    }

    apply_output_order(
        accumulated,
        &projection,
        outer_order,
        outer_limit,
        outer_offset,
        outer_ties,
    )
}

/// Lower `[LEFT] ARRAY JOIN` (`T151`). The table descriptor only fixes the
/// column names for the scan; the join itself works on input-row positions.
fn array_join_node(
    table: &spacestorage_query::columnar_ir::ColumnarTableInfo,
    input: RelationalNode,
    join: BoundArrayJoin,
) -> RelationalNode {
    let items = join
        .items
        .into_iter()
        .map(|item| ArrayJoinItem {
            expr: lower_expr(table, item.expr),
            element_domain: item.element_domain,
            target: item.target,
            alias: item.alias_ordinal,
            alias_name: item.alias,
        })
        .collect();
    RelationalNode::ArrayJoin(ArrayJoinNode {
        input: Box::new(input),
        left: join.left,
        items,
    })
}

fn bound_source_node(source: BoundSource) -> RelationalNode {
    if let Some(function) = source.function {
        return RelationalNode::TableFunction(TableFunctionNode {
            function: function.function,
            columns: function.columns,
            args: function.args,
            rows: function.rows,
            alias: source.alias,
        });
    }
    match source.query {
        Some(query) => {
            let table = query.table.clone();
            select_node(&table, *query, &[])
        }
        None => RelationalNode::Scan(ScanNode {
            source: source.descriptor.source.clone(),
            // A multi-source plan concatenates whole descriptors, so every
            // position stays stable; read all columns from each source.
            projection: Vec::new(),
            alias: source.alias,
            final_state: false,
            predicates: Vec::new(),
            sample: None,
        }),
    }
}

fn join_node(
    table: &spacestorage_query::columnar_ir::ColumnarTableInfo,
    left: RelationalNode,
    join: BoundJoin,
) -> RelationalNode {
    let right = bound_source_node(join.right);
    RelationalNode::Join(JoinNode {
        left: Box::new(left),
        right: Box::new(right),
        kind: join.kind,
        on: join
            .on
            .into_iter()
            .map(|(left, right)| (position_ref(left), position_ref(right)))
            .collect(),
        global: join.global,
        residual: join.residual.map(|expr| lower_expr(table, expr)),
        asof: join
            .asof
            .map(|(left, right)| (position_ref(left), position_ref(right))),
    })
}

fn position_ref(ordinal: u16) -> ColumnRef {
    ColumnRef {
        relation: None,
        name: String::new(),
        ordinal,
    }
}

fn finish_select(
    table: spacestorage_query::columnar_ir::ColumnarTableInfo,
    select: BoundSelect,
    input: RelationalNode,
) -> RelationalNode {
    if select.is_aggregate() {
        aggregate_node(&table, select, input)
    } else {
        plain_select(&table, select, input)
    }
}

fn apply_output_order(
    input: RelationalNode,
    projection: &[BoundOutput],
    order: Vec<BoundOrder>,
    limit: Option<u64>,
    offset: u64,
    with_ties: bool,
) -> RelationalNode {
    if order.is_empty() {
        return match limit {
            Some(limit) => RelationalNode::Limit(LimitNode {
                input: Box::new(input),
                limit,
                offset,
            }),
            None => input,
        };
    }
    let keys: Vec<SortKey> = order
        .into_iter()
        .map(|order| {
            let (position, descending) = match order {
                BoundOrder::Output {
                    position,
                    descending,
                    ..
                } => (position, descending),
                BoundOrder::Source { expr, descending } => {
                    let position = projection
                        .iter()
                        .position(|output| output.expr == expr)
                        .map(|position| u16::try_from(position).unwrap_or(u16::MAX))
                        .unwrap_or(u16::MAX);
                    (position, descending)
                }
            };
            SortKey {
                expr: Expr::Column(position_ref(position)),
                descending,
            }
        })
        .collect();
    RelationalNode::Sort(SortNode {
        input: Box::new(input),
        keys,
        limit,
        offset,
        with_ties,
    })
}

fn set_op_kind(kind: crate::ast::SetOpKind) -> SetOpKind {
    match kind {
        crate::ast::SetOpKind::Union => SetOpKind::Union,
        crate::ast::SetOpKind::UnionAll => SetOpKind::UnionAll,
        crate::ast::SetOpKind::Intersect => SetOpKind::Intersect,
        crate::ast::SetOpKind::Except => SetOpKind::Except,
    }
}


fn plain_select(
    table: &spacestorage_query::columnar_ir::ColumnarTableInfo,
    select: BoundSelect,
    input: RelationalNode,
) -> RelationalNode {
    let BoundSelect {
        projection,
        order,
        limit,
        offset,
        with_ties,
        ..
    } = select;

    let mut items: Vec<Projection> = projection
        .into_iter()
        .map(|projected| lower_projection(table, projected))
        .collect();
    let visible = items.len();

    // `ORDER BY` may name an expression that is not in the SELECT list. The key
    // is projected below the sort and dropped again above it (`FR-CH-010`).
    let mut keys: Vec<SortKey> = Vec::new();
    for key in order {
        let BoundOrder::Source { expr, descending } = key else {
            unreachable!("a plain SELECT has no aggregate output positions");
        };
        let lowered = lower_expr(table, expr);
        let position = match items.iter().position(|item| item.expr == lowered) {
            Some(position) => position,
            None => {
                items.push(Projection {
                    expr: lowered,
                    alias: None,
                });
                items.len() - 1
            }
        };
        keys.push(SortKey {
            expr: Expr::Column(position_ref(u16::try_from(position).unwrap_or(u16::MAX))),
            descending,
        });
    }

    let mut node = RelationalNode::Project(ProjectNode {
        input: Box::new(input),
        items: items.clone(),
    });

    if !keys.is_empty() {
        node = RelationalNode::Sort(SortNode {
            input: Box::new(node),
            keys,
            limit,
            offset,
            with_ties,
        });
    } else if let Some(limit) = limit {
        node = RelationalNode::Limit(LimitNode {
            input: Box::new(node),
            limit,
            offset,
        });
    }

    // Drop the hidden sort keys; the wire output is exactly the SELECT list.
    if items.len() > visible {
        let outputs: Vec<Projection> = items
            .iter()
            .take(visible)
            .enumerate()
            .map(|(position, item)| Projection {
                expr: Expr::Column(position_ref(u16::try_from(position).unwrap_or(u16::MAX))),
                alias: item.alias.clone(),
            })
            .collect();
        node = RelationalNode::Project(ProjectNode {
            input: Box::new(node),
            items: outputs,
        });
    }
    node
}

fn aggregate_node(
    table: &spacestorage_query::columnar_ir::ColumnarTableInfo,
    select: BoundSelect,
    input: RelationalNode,
) -> RelationalNode {
    let BoundSelect {
        projection,
        distinct,
        group_by,
        group_sets,
        with_totals,
        aggregates,
        having,
        order,
        limit,
        offset,
        with_ties,
        ..
    } = select;

    let group_by = group_by
        .into_iter()
        .map(|expr| lower_expr(table, expr))
        .collect();
    let aggregates = aggregates
        .into_iter()
        .map(|aggregate| AggregateCall {
            function: aggregate.function,
            args: aggregate
                .args
                .into_iter()
                .map(|arg| lower_expr(table, arg))
                .collect(),
            distinct: aggregate.distinct,
            alias: aggregate.alias,
            limit: aggregate.limit,
            output_state: false,
        })
        .collect();
    let mut outputs: Vec<Projection> = projection
        .into_iter()
        .map(|projected| lower_projection(table, projected))
        .collect();
    let visible = outputs.len();
    let having = having.map(|expr| lower_expr(table, expr));
    let sets = match group_sets {
        crate::ast::GroupSet::None => GroupSets::None,
        crate::ast::GroupSet::Rollup => GroupSets::Rollup,
        crate::ast::GroupSet::Cube => GroupSets::Cube,
    };

    // A window-era `ORDER BY` may resolve to a hidden output (`position ==
    // u16::MAX`); append it so the sort can address it, then drop it below.
    let mut keys: Vec<SortKey> = Vec::new();
    for order in order {
        let BoundOrder::Output {
            position,
            expr,
            descending,
        } = order
        else {
            unreachable!("an aggregate SELECT sorts by output position");
        };
        let position = if position == u16::MAX {
            outputs.push(lower_projection(
                table,
                BoundOutput {
                    expr,
                    alias: None,
                },
            ));
            u16::try_from(outputs.len() - 1).unwrap_or(u16::MAX)
        } else {
            position
        };
        keys.push(SortKey {
            expr: Expr::Column(position_ref(position)),
            descending,
        });
    }

    let mut node = RelationalNode::Aggregate(AggregateNode {
        input: Box::new(input),
        group_by,
        aggregates,
        outputs: outputs.clone(),
        having,
        sets,
        with_totals,
        distinct,
    });

    if !keys.is_empty() {
        node = RelationalNode::Sort(SortNode {
            input: Box::new(node),
            keys,
            limit,
            offset,
            with_ties,
        });
    } else if let Some(limit) = limit {
        node = RelationalNode::Limit(LimitNode {
            input: Box::new(node),
            limit,
            offset,
        });
    }

    if outputs.len() > visible {
        let items: Vec<Projection> = (0..visible)
            .map(|position| Projection {
                expr: Expr::Column(position_ref(u16::try_from(position).unwrap_or(u16::MAX))),
                alias: outputs[position].alias.clone(),
            })
            .collect();
        node = RelationalNode::Project(ProjectNode {
            input: Box::new(node),
            items,
        });
    }
    node
}

fn window_node(
    table: &spacestorage_query::columnar_ir::ColumnarTableInfo,
    select: BoundSelect,
    input: RelationalNode,
) -> RelationalNode {
    let BoundSelect {
        projection,
        windows,
        order,
        limit,
        offset,
        with_ties,
        ..
    } = select;

    let calls: Vec<WindowCall> = windows
        .into_iter()
        .map(|window| WindowCall {
            function: window.function,
            args: window
                .args
                .into_iter()
                .map(|arg| lower_expr(table, arg))
                .collect(),
            partition_by: window
                .partition_by
                .into_iter()
                .map(|key| lower_expr(table, key))
                .collect(),
            order_by: window
                .order_by
                .into_iter()
                .map(|(key, descending)| SortKey {
                    expr: lower_expr(table, key),
                    descending,
                })
                .collect(),
            frame: WindowFrame {
                kind: match window.frame.kind {
                    crate::sema::FrameKind::Rows => FrameKind::Rows,
                    crate::sema::FrameKind::Range => FrameKind::Range,
                },
                start: frame_bound(window.frame.start),
                end: frame_bound(window.frame.end),
            },
        })
        .collect();

    let mut outputs: Vec<Projection> = projection
        .into_iter()
        .map(|projected| lower_projection(table, projected))
        .collect();
    let visible = outputs.len();

    let mut keys: Vec<SortKey> = Vec::new();
    for order in order {
        let BoundOrder::Output {
            position,
            expr,
            descending,
        } = order
        else {
            unreachable!("a window SELECT sorts by output position");
        };
        let position = if position == u16::MAX {
            outputs.push(lower_projection(
                table,
                BoundOutput {
                    expr,
                    alias: None,
                },
            ));
            u16::try_from(outputs.len() - 1).unwrap_or(u16::MAX)
        } else {
            position
        };
        keys.push(SortKey {
            expr: Expr::Column(position_ref(position)),
            descending,
        });
    }

    let mut node = RelationalNode::Window(WindowNode {
        input: Box::new(input),
        calls,
        outputs: outputs.clone(),
    });

    if !keys.is_empty() {
        node = RelationalNode::Sort(SortNode {
            input: Box::new(node),
            keys,
            limit,
            offset,
            with_ties,
        });
    } else if let Some(limit) = limit {
        node = RelationalNode::Limit(LimitNode {
            input: Box::new(node),
            limit,
            offset,
        });
    }

    if outputs.len() > visible {
        let items: Vec<Projection> = (0..visible)
            .map(|position| Projection {
                expr: Expr::Column(position_ref(u16::try_from(position).unwrap_or(u16::MAX))),
                alias: outputs[position].alias.clone(),
            })
            .collect();
        node = RelationalNode::Project(ProjectNode {
            input: Box::new(node),
            items,
        });
    }
    node
}

fn frame_bound(bound: crate::sema::FrameBound) -> FrameBound {
    match bound {
        crate::sema::FrameBound::UnboundedPreceding => FrameBound::UnboundedPreceding,
        crate::sema::FrameBound::Preceding(value) => FrameBound::Preceding(value),
        crate::sema::FrameBound::CurrentRow => FrameBound::CurrentRow,
        crate::sema::FrameBound::Following(value) => FrameBound::Following(value),
        crate::sema::FrameBound::UnboundedFollowing => FrameBound::UnboundedFollowing,
    }
}

fn lower_projection(
    table: &spacestorage_query::columnar_ir::ColumnarTableInfo,
    projected: BoundOutput,
) -> Projection {
    Projection {
        expr: lower_expr(table, projected.expr),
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
        BoundExpr::AggregateRef(position) => Expr::AggregateRef(position),
        BoundExpr::GroupKey(position) => Expr::GroupKey(position),
        BoundExpr::WindowRef(position) => Expr::WindowRef(position),
        BoundExpr::Unary { op, expr } => Expr::Unary {
            op: match op {
                crate::ast::UnaryOp::Neg => UnaryOp::Neg,
                crate::ast::UnaryOp::Not => UnaryOp::Not,
            },
            expr: Box::new(lower_expr(table, *expr)),
        },
        BoundExpr::Cast {
            expr,
            domain,
            mode,
        } => Expr::Cast {
            expr: Box::new(lower_expr(table, *expr)),
            domain,
            mode,
        },
        BoundExpr::Call {
            function,
            args,
            domain,
        } => Expr::Call {
            function,
            args: args
                .into_iter()
                .map(|arg| lower_expr(table, arg))
                .collect(),
            domain,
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
        BoundExpr::ScalarSubquery(statement) => {
            Expr::ScalarSubquery(Box::new(lower(*statement).root))
        }
        BoundExpr::Exists { subquery, negated } => Expr::Exists {
            subquery: Box::new(lower(*subquery).root),
            negated,
        },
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

fn partition_ref(partition: &crate::sema::BoundPartitionRef) -> spacestorage_query::relational::PartitionRef {
    spacestorage_query::relational::PartitionRef {
        text: partition.text.clone(),
        by_id: partition.by_id,
    }
}

fn table_identity(
    info: &spacestorage_query::columnar_ir::ColumnarTableInfo,
) -> spacestorage_query::relational::TableIdentity {
    spacestorage_query::relational::TableIdentity {
        database: info.database.clone(),
        table: info.name.clone(),
        table_id: info.table_id,
    }
}

fn read_consistency(settings: &BTreeMap<String, String>) -> ReadConsistency {    match settings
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
