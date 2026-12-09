//! T014: AST → relational IR, asserting node trees (`contracts/ir-lowering.md` §2).

use spacestorage_chsql::lower::lower;
use spacestorage_chsql::{parse, sema};
use spacestorage_query::columnar_ir::{
    ColumnDef, ColumnarTableInfo, PartitionSpec, SystemTable, TableSource,
};
use spacestorage_query::relational::{
    BinaryOp, DdlOp, Expr, RelationalNode, RelationalPlan,
};
use spacestorage_types::ValueDomain;
use uuid::Uuid;

fn column(name: &str, ordinal: u16, domain: ValueDomain) -> ColumnDef {
    ColumnDef {
        name: name.into(),
        ordinal,
        domain,
        nullable: false,
        default: Some("0".into()),
        comment: None,
        codec: None,
    }
}

fn descriptor() -> ColumnarTableInfo {
    ColumnarTableInfo {
        table_id: Uuid::nil(),
        namespace: "default".into(),
        database: "default".into(),
        name: "t".into(),
        engine: "MergeTree".into(),
        columns: vec![
            column("a", 0, ValueDomain::Uint64),
            column("b", 1, ValueDomain::Uint64),
            column("k", 2, ValueDomain::Uint64),
            column("d", 3, ValueDomain::Date),
        ],
        order_by: vec!["d".into()],
        primary_key: vec!["d".into()],
        partition_by: PartitionSpec::ToYYYYMM {
            column: "d".into(),
        },
        schema_version: 1,
        index_granularity: 8192,
        settings: Default::default(),
        create_query: String::new(),
        sample_by: None,
        source: TableSource::User {
            database: "default".into(),
            table: "t".into(),
        },
    }
}

fn lower_sql(sql: &str) -> RelationalPlan {
    let info = descriptor();
    let statement = parse(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    let bound = sema::bind(&statement, &info, "default", "default")
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
    lower(bound)
}

fn names(plan: &RelationalPlan) -> Vec<String> {
    match &plan.root {
        RelationalNode::Project(project) => project
            .items
            .iter()
            .filter_map(|item| match &item.expr {
                Expr::Column(column) => Some(column.name.clone()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

#[test]
fn lower_matrix() {
    // SELECT a, b FROM t
    let plan = lower_sql("SELECT a, b FROM t");
    assert_eq!(names(&plan), vec!["a", "b"]);
    let RelationalNode::Project(project) = &plan.root else {
        panic!("expected Project, got {:?}", plan.root);
    };
    let RelationalNode::Scan(scan) = project.input.as_ref() else {
        panic!("expected Scan, got {:?}", project.input);
    };
    assert_eq!(
        scan.projection.iter().map(|c| c.ordinal).collect::<Vec<_>>(),
        vec![0, 1]
    );

    // SELECT * FROM t — an empty scan projection means every column.
    let plan = lower_sql("SELECT * FROM t");
    let RelationalNode::Project(project) = &plan.root else {
        panic!("expected Project");
    };
    assert_eq!(project.items.len(), 4);
    let RelationalNode::Scan(scan) = project.input.as_ref() else {
        panic!("expected Scan");
    };
    assert!(scan.projection.is_empty());

    // WHERE → Project{ Filter{ Scan } }
    let plan = lower_sql("SELECT a FROM t WHERE a > 1");
    let RelationalNode::Project(project) = &plan.root else {
        panic!("expected Project");
    };
    let RelationalNode::Filter(filter) = project.input.as_ref() else {
        panic!("expected Filter, got {:?}", project.input);
    };
    assert!(matches!(
        filter.predicate,
        Expr::Binary {
            op: BinaryOp::Gt,
            ..
        }
    ));

    // ORDER BY a non-projected column: Project → Sort → Project. The hidden sort
    // key is projected below the Sort and dropped above it.
    let plan = lower_sql("SELECT a FROM t ORDER BY k");
    let RelationalNode::Project(outer) = &plan.root else {
        panic!("expected Project, got {:?}", plan.root);
    };
    assert_eq!(
        outer
            .items
            .iter()
            .filter_map(|item| match &item.expr {
                Expr::Column(column) => Some(column.ordinal),
                _ => None,
            })
            .collect::<Vec<_>>(),
        vec![0]
    );
    let RelationalNode::Sort(sort) = outer.input.as_ref() else {
        panic!("expected Sort under Project");
    };
    let Expr::Column(key) = &sort.keys[0].expr else {
        panic!("expected column sort key, got {:?}", sort.keys[0].expr);
    };
    assert_eq!(key.ordinal, 1);
    let RelationalNode::Project(inner) = sort.input.as_ref() else {
        panic!("expected Project under Sort");
    };
    assert_eq!(
        inner
            .items
            .iter()
            .filter_map(|item| match &item.expr {
                Expr::Column(column) => Some(column.ordinal),
                _ => None,
            })
            .collect::<Vec<_>>(),
        vec![0, 2]
    );
    let RelationalNode::Scan(scan) = inner.input.as_ref() else {
        panic!("expected Scan under Project");
    };
    assert_eq!(
        scan.projection.iter().map(|c| c.ordinal).collect::<Vec<_>>(),
        vec![0, 2]
    );

    // LIMIT/OFFSET
    let plan = lower_sql("SELECT a FROM t LIMIT 5 OFFSET 2");
    let RelationalNode::Limit(limit) = &plan.root else {
        panic!("expected Limit, got {:?}", plan.root);
    };
    assert_eq!((limit.limit, limit.offset), (5, 2));

    // INSERT … VALUES
    let plan = lower_sql("INSERT INTO t (a, b) VALUES (1, 2)");
    let RelationalNode::Insert(insert) = &plan.root else {
        panic!("expected Insert, got {:?}", plan.root);
    };
    assert_eq!(
        insert.columns.iter().map(|c| c.ordinal).collect::<Vec<_>>(),
        vec![0, 1]
    );
    let RelationalNode::Values(values) = insert.input.as_ref() else {
        panic!("expected Values");
    };
    assert_eq!(values.width, 2);
    assert_eq!(values.rows.len(), 1);

    // INSERT … SELECT → Insert{ Project{ Scan } }
    let plan = lower_sql("INSERT INTO t SELECT * FROM t");
    let RelationalNode::Insert(insert) = &plan.root else {
        panic!("expected Insert");
    };
    assert!(matches!(insert.input.as_ref(), RelationalNode::Project(_)));

    // CETREATE / DROP
    let plan = lower_sql(
        "CREATE TABLE t (d Date) ENGINE = MergeTree() ORDER BY d",
    );
    let RelationalNode::Ddl(ddl) = &plan.root else {
        panic!("expected Ddl");
    };
    assert!(matches!(ddl.op, DdlOp::Create { .. }));
    let plan = lower_sql("DROP TABLE IF EXISTS t");
    let RelationalNode::Ddl(ddl) = &plan.root else {
        panic!("expected Ddl");
    };
    assert!(matches!(
        ddl.op,
        DdlOp::Drop {
            if_exists: true,
            ..
        }
    ));

    // BETWEEN expands to an AND of two comparisons.
    let plan = lower_sql("SELECT a FROM t WHERE a BETWEEN 1 AND 5");
    let RelationalNode::Project(project) = &plan.root else {
        panic!("expected Project");
    };
    let RelationalNode::Filter(filter) = project.input.as_ref() else {
        panic!("expected Filter");
    };
    let Expr::Binary {
        op: BinaryOp::And,
        left,
        right,
    } = &filter.predicate
    else {
        panic!("expected AND, got {:?}", filter.predicate);
    };
    assert!(matches!(
        left.as_ref(),
        Expr::Binary {
            op: BinaryOp::GtEq,
            ..
        }
    ));
    assert!(matches!(
        right.as_ref(),
        Expr::Binary {
            op: BinaryOp::LtEq,
            ..
        }
    ));

    // IN expands to an OR of equalities.
    let plan = lower_sql("SELECT a FROM t WHERE a IN (1, 2)");
    let RelationalNode::Project(project) = &plan.root else {
        panic!("expected Project");
    };
    let RelationalNode::Filter(filter) = project.input.as_ref() else {
        panic!("expected Filter");
    };
    assert!(matches!(
        filter.predicate,
        Expr::Binary {
            op: BinaryOp::Or,
            ..
        }
    ));

    // EXPLAIN wraps the inner plan and changes no semantics.
    let plan = lower_sql("EXPLAIN SELECT a FROM t");
    assert!(matches!(plan.root, RelationalNode::Explain(_)));

    // system.parts is a system scan.
    let mut system = descriptor();
    system.name = "parts".into();
    system.database = "system".into();
    system.source = TableSource::System(SystemTable::Parts);
    let statement = parse("SELECT * FROM system.parts").unwrap();
    let bound = sema::bind(&statement, &system, "default", "default").unwrap();
    let plan = lower(bound);
    let RelationalNode::Project(project) = &plan.root else {
        panic!("expected Project");
    };
    let RelationalNode::Scan(scan) = project.input.as_ref() else {
        panic!("expected Scan");
    };
    assert_eq!(scan.source, TableSource::System(SystemTable::Parts));
}
