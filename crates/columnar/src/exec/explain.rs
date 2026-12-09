//! `EXPLAIN` text rendering from the executed physical plan (`T154`).
//!
//! The renderers read the same [`RelationalNode`] tree the executor ran, plus the
//! counters that execution produced. They never invent a plan: `AST`/`SYNTAX`
//! text comes from `chsql` and the other kinds walk the real node tree.

use spacestorage_query::relational::{ExplainKind, RelationalNode};

use super::{DataSet, ScanCounters};

pub fn schema() -> Vec<spacestorage_query::capability::ColumnMeta> {
    vec![spacestorage_query::capability::ColumnMeta {
        name: "explain".into(),
        domain: spacestorage_types::ValueDomain::Utf8,
        nullable: false,
    }]
}

/// One `String` row carrying the rendered text.
pub fn text_result(text: &str) -> DataSet {
    let mut data = DataSet {
        rows: 1,
        ..DataSet::default()
    };
    data.domains.insert(0, spacestorage_types::ValueDomain::Utf8);
    data.columns.insert(0, vec![spacestorage_query::relational::LiteralValue::String(text.to_string())]);
    data
}

pub fn render(
    input: &RelationalNode,
    kind: ExplainKind,
    counters: ScanCounters,
    rows: u64,
    projection: Option<&spacestorage_query::columnar_ir::ProjectionRead>,
) -> String {
    let mut out = String::new();
    let header = match kind {
        ExplainKind::Ast => "AST",
        ExplainKind::Syntax => "SYNTAX",
        ExplainKind::Plan => "PLAN",
        ExplainKind::Pipeline => "PIPELINE",
        ExplainKind::Estimate => "ESTIMATE",
    };
    out.push_str(&format!("EXPLAIN {header}\n"));
    match kind {
        ExplainKind::Estimate => {
            write_projection(projection, &mut out);
            out.push_str(&format!(
                "rows={rows} parts={} granules={} bytes={}\n",
                counters.parts_read, counters.granules_read, counters.bytes_read
            ));
        }
        ExplainKind::Pipeline => {
            write_projection(projection, &mut out);
            write_pipeline(input, 0, &mut out);
            out.push_str(&format!(
                "profile: parts={} granules={} rows={} bytes={}\n",
                counters.parts_read, counters.granules_read, rows, counters.bytes_read
            ));
        }
        _ => {
            write_projection(projection, &mut out);
            write_plan(input, 0, &mut out);
            out.push_str(&format!(
                "profile: parts={} granules={} rows={} bytes={}\n",
                counters.parts_read, counters.granules_read, rows, counters.bytes_read
            ));
        }
    }
    out
}

/// `025` W5 `T200`: name the read source the cost model actually chose.
fn write_projection(
    projection: Option<&spacestorage_query::columnar_ir::ProjectionRead>,
    out: &mut String,
) {
    match projection {
        Some(projection) => out.push_str(&format!(
            "projection: {} parts={} estimate={} base={}\n",
            projection.name,
            projection.parts.len(),
            projection.estimated_rows,
            projection.base_rows
        )),
        None => out.push_str("projection: none (base parts)\n"),
    }
}

fn write_plan(node: &RelationalNode, level: usize, out: &mut String) {
    let indent = "  ".repeat(level);
    match node {
        RelationalNode::Scan(scan) => {
            out.push_str(&format!(
                "{indent}Scan[{}] columns={} final={} sample={} predicates={}\n",
                source_name(&scan.source),
                scan.projection.len(),
                scan.final_state,
                scan.sample.is_some(),
                scan.predicates.len()
            ));
        }
        RelationalNode::Values(values) => {
            out.push_str(&format!(
                "{indent}Values rows={} width={}\n",
                values.rows.len(),
                values.width
            ));
        }
        RelationalNode::Filter(filter) => {
            out.push_str(&format!("{indent}Filter\n"));
            write_plan(&filter.input, level + 1, out);
        }
        RelationalNode::ArrayJoin(join) => {
            out.push_str(&format!(
                "{indent}ArrayJoin left={} items={}\n",
                join.left,
                join.items.len()
            ));
            write_plan(&join.input, level + 1, out);
        }
        RelationalNode::Project(project) => {
            out.push_str(&format!("{indent}Project items={}\n", project.items.len()));
            write_plan(&project.input, level + 1, out);
        }
        RelationalNode::Sort(sort) => {
            out.push_str(&format!(
                "{indent}Sort keys={} limit={:?} offset={} ties={}\n",
                sort.keys.len(),
                sort.limit,
                sort.offset,
                sort.with_ties
            ));
            write_plan(&sort.input, level + 1, out);
        }
        RelationalNode::Limit(limit) => {
            out.push_str(&format!(
                "{indent}Limit limit={} offset={}\n",
                limit.limit, limit.offset
            ));
            write_plan(&limit.input, level + 1, out);
        }
        RelationalNode::Join(join) => {
            out.push_str(&format!(
                "{indent}Join kind={:?} keys={} global={}\n",
                join.kind,
                join.on.len(),
                join.global
            ));
            write_plan(&join.left, level + 1, out);
            write_plan(&join.right, level + 1, out);
        }
        RelationalNode::Aggregate(aggregate) => {
            out.push_str(&format!(
                "{indent}Aggregate groups={} calls={} outputs={} totals={}\n",
                aggregate.group_by.len(),
                aggregate.aggregates.len(),
                aggregate.outputs.len(),
                aggregate.with_totals
            ));
            write_plan(&aggregate.input, level + 1, out);
        }
        RelationalNode::Window(window) => {
            out.push_str(&format!(
                "{indent}Window calls={} outputs={}\n",
                window.calls.len(),
                window.outputs.len()
            ));
            write_plan(&window.input, level + 1, out);
        }
        RelationalNode::SetOp(setop) => {
            out.push_str(&format!("{indent}SetOp {:?}\n", setop.op));
            for input in &setop.inputs {
                write_plan(input, level + 1, out);
            }
        }
        RelationalNode::Insert(insert) => {
            out.push_str(&format!(
                "{indent}Insert {}.{}\n",
                insert.target.database, insert.target.table
            ));
            write_plan(&insert.input, level + 1, out);
        }
        RelationalNode::Ddl(ddl) => {
            out.push_str(&format!("{indent}Ddl {:?}\n", ddl.op));
        }
        RelationalNode::Explain(explain) => {
            out.push_str(&format!("{indent}Explain {:?}\n", explain.kind));
            write_plan(&explain.input, level + 1, out);
        }
        RelationalNode::Distributed(distributed) => {
            // `FR-CH-033`: EXPLAIN describes the coordinator and every shard
            // fragment that will actually run.
            out.push_str(&format!(
                "{indent}Distributed cluster={} table={}.{} shards={} merge={:?}\n",
                distributed.cluster,
                distributed.database,
                distributed.table,
                distributed.fragments.len(),
                distributed.coordinator.merge
            ));
            for fragment in &distributed.fragments {
                out.push_str(&format!(
                    "{}  Shard {} replica {} ({})\n",
                    indent, fragment.shard, fragment.replica.node_name, fragment.replica.address
                ));
                write_plan(&fragment.plan.root, level + 2, out);
            }
        }
        RelationalNode::Catalog(catalog) => {
            out.push_str(&format!(
                "{indent}Catalog {:?} rows={} columns={}\n",
                catalog.statement,
                catalog.rows.len(),
                catalog.columns.len()
            ));
        }
        RelationalNode::TableFunction(table) => {
            out.push_str(&format!(
                "{indent}TableFunction {} columns={} args={}\n",
                table.function,
                table.columns.len(),
                table.args.len()
            ));
        }
    }
}

fn write_pipeline(node: &RelationalNode, level: usize, out: &mut String) {
    let indent = "  ".repeat(level);
    out.push_str(&format!("{indent}{}\n", stage_name(node)));
    match node {
        RelationalNode::Filter(filter) => write_pipeline(&filter.input, level + 1, out),
        RelationalNode::ArrayJoin(join) => write_pipeline(&join.input, level + 1, out),
        RelationalNode::Project(project) => write_pipeline(&project.input, level + 1, out),
        RelationalNode::Sort(sort) => write_pipeline(&sort.input, level + 1, out),
        RelationalNode::Limit(limit) => write_pipeline(&limit.input, level + 1, out),
        RelationalNode::Join(join) => {
            write_pipeline(&join.left, level + 1, out);
            write_pipeline(&join.right, level + 1, out);
        }
        RelationalNode::Aggregate(aggregate) => write_pipeline(&aggregate.input, level + 1, out),
        RelationalNode::Window(window) => write_pipeline(&window.input, level + 1, out),
        RelationalNode::SetOp(setop) => {
            for input in &setop.inputs {
                write_pipeline(input, level + 1, out);
            }
        }
        RelationalNode::Insert(insert) => write_pipeline(&insert.input, level + 1, out),
        RelationalNode::Explain(explain) => write_pipeline(&explain.input, level + 1, out),
        RelationalNode::Scan(_)
        | RelationalNode::Values(_)
        | RelationalNode::Ddl(_)
        | RelationalNode::Catalog(_)
        | RelationalNode::Distributed(_)
        | RelationalNode::TableFunction(_) => {}
    }
}

fn stage_name(node: &RelationalNode) -> &'static str {
    match node {
        RelationalNode::Scan(_) => "Read",
        RelationalNode::Values(_) => "Values",
        RelationalNode::Filter(_) => "Filter",
        RelationalNode::ArrayJoin(_) => "ArrayJoin",
        RelationalNode::Project(_) => "Project",
        RelationalNode::Sort(_) => "Sort",
        RelationalNode::Limit(_) => "Limit",
        RelationalNode::Join(_) => "Join",
        RelationalNode::Aggregate(_) => "Aggregate",
        RelationalNode::Window(_) => "Window",
        RelationalNode::SetOp(_) => "SetOp",
        RelationalNode::Insert(_) => "Insert",
        RelationalNode::Ddl(_) => "Ddl",
        RelationalNode::Explain(_) => "Explain",
        RelationalNode::Catalog(_) => "Catalog",
        RelationalNode::Distributed(_) => "Distributed",
        RelationalNode::TableFunction(_) => "TableFunction",
    }
}

fn source_name(source: &spacestorage_query::columnar_ir::TableSource) -> String {
    match source {
        spacestorage_query::columnar_ir::TableSource::User { database, table } => {
            format!("{database}.{table}")
        }
        spacestorage_query::columnar_ir::TableSource::System(table) => {
            format!("system.{table:?}")
        }
    }
}
