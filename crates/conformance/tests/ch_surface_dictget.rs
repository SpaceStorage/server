//! `025` T196 gate: `dictGet`/`dictHas` read real configured data with correct
//! defaults and hierarchy semantics, and every dictionary read is authorized
//! per dictionary/tenant (`FR-CH-162/164/181`).

#![cfg(feature = "ch-surface")]

mod support;

use support::ch;

use std::sync::Arc;

use spacestorage_columnar::engine::ColumnarEngine;
use spacestorage_query::capability::ColumnarResult;
use spacestorage_query::columnar_ir::ColumnarTableInfo;
use spacestorage_query::relational::LiteralValue;

async fn create_table(
    engine: &Arc<ColumnarEngine>,
    sql: &str,
    name: &str,
) -> ColumnarTableInfo {
    let plan = ch::plan_for(sql, &ch::stub(name), "default", "default").unwrap();
    ch::run(engine, plan).await.unwrap();
    engine
        .catalog()
        .lookup("default", Some("default"), name)
        .unwrap()
}

fn plan_with(
    engine: &Arc<ColumnarEngine>,
    resolver: &ch::MapResolver,
    sql: &str,
) -> Result<spacestorage_query::relational::RelationalPlan, spacestorage_chsql::ClickHouseError> {
    ch::plan_with_resolver(sql, resolver, "default", "default")
}

async fn create_dictionary(engine: &Arc<ColumnarEngine>) {
    let tables = ch::catalog_tables(engine, "default");
    let resolver = ch::MapResolver::new(&tables);
    let plan = plan_with(
        engine,
        &resolver,
        "CREATE DICTIONARY d (\
            id UInt64, name String DEFAULT 'unknown', parent UInt64 HIERARCHICAL\
         ) PRIMARY KEY id \
         SOURCE(CLICKHOUSE(TABLE 'default.dsrc')) LAYOUT(FLAT()) LIFETIME(1)",
    )
    .unwrap();
    ch::run(engine, plan).await.unwrap();
}

async fn fixture() -> (Arc<ColumnarEngine>, tempfile::TempDir) {
    let (engine, dir) = ch::open_engine().await;
    let source = create_table(
        &engine,
        "CREATE TABLE dsrc (id UInt64, name String, parent UInt64) \
         ENGINE = MergeTree() ORDER BY id",
        "dsrc",
    )
    .await;
    let plan = ch::plan_for(
        "INSERT INTO dsrc VALUES (1, 'one', 0), (2, 'two', 1), (3, 'three', 2)",
        &source,
        "default",
        "default",
    )
    .unwrap();
    ch::run(&engine, plan).await.unwrap();
    create_dictionary(&engine).await;
    (engine, dir)
}

async fn select(engine: &Arc<ColumnarEngine>, sql: &str) -> ColumnarResult {
    let tables = ch::catalog_tables(engine, "default");
    let resolver = ch::MapResolver::new(&tables);
    let plan = plan_with(engine, &resolver, sql).unwrap();
    ch::run(engine, plan).await.unwrap()
}

fn one(result: &ColumnarResult) -> LiteralValue {
    let rows = ch::result_rows(result);
    assert_eq!(rows.len(), 1, "{rows:?}");
    rows[0][0].clone()
}

/// T196: the whole `dictGet` family reads the loaded source, applies declared
/// defaults and walks the declared hierarchy.
#[tokio::test]
async fn dict_get_family_reads_real_data_defaults_and_hierarchy() {
    let (engine, _dir) = fixture().await;

    assert_eq!(
        one(&select(&engine, "SELECT dictGet('d', 'name', 1) FROM dsrc WHERE id = 1").await),
        LiteralValue::String("one".into())
    );
    assert_eq!(
        one(&select(&engine, "SELECT dictGet('d', 'name', 2) FROM dsrc WHERE id = 1").await),
        LiteralValue::String("two".into())
    );

    assert_eq!(
        one(
            &select(
                &engine,
                "SELECT dictGetOrDefault('d', 'name', 99, 'missing') FROM dsrc WHERE id = 1",
            )
            .await
        ),
        LiteralValue::String("missing".into())
    );
    assert_eq!(
        one(&select(&engine, "SELECT dictGetOrDefault('d', 'name', 2, 'missing') FROM dsrc WHERE id = 1").await),
        LiteralValue::String("two".into())
    );

    // A missing key without an explicit default serves the declared DEFAULT,
    // never another row and never a NULL masquerading as data.
    assert_eq!(
        one(&select(&engine, "SELECT dictGet('d', 'name', 99) FROM dsrc WHERE id = 1").await),
        LiteralValue::String("unknown".into())
    );

    assert_eq!(
        one(&select(&engine, "SELECT dictHas('d', 2) FROM dsrc WHERE id = 1").await),
        LiteralValue::UInt(1)
    );
    assert_eq!(
        one(&select(&engine, "SELECT dictHas('d', 99) FROM dsrc WHERE id = 1").await),
        LiteralValue::UInt(0)
    );

    assert_eq!(
        one(&select(&engine, "SELECT dictGetRoot('d', 3) FROM dsrc WHERE id = 1").await),
        LiteralValue::UInt(1)
    );
    assert_eq!(
        one(&select(&engine, "SELECT dictGetHierarchy('d', 3) FROM dsrc WHERE id = 1").await),
        LiteralValue::Array(vec![
            LiteralValue::UInt(3),
            LiteralValue::UInt(2),
            LiteralValue::UInt(1),
        ])
    );
    assert_eq!(
        one(&select(&engine, "SELECT dictIsIn('d', 3, 1) FROM dsrc WHERE id = 1").await),
        LiteralValue::UInt(1)
    );
    assert_eq!(
        one(&select(&engine, "SELECT dictIsIn('d', 1, 3) FROM dsrc WHERE id = 1").await),
        LiteralValue::UInt(0)
    );
}

/// T196: `dictGet` is resolved from the live catalog, so a non-dictionary table
/// and an undeclared attribute are refused by name instead of served as data.
#[tokio::test]
async fn dict_get_refuses_a_non_dictionary_and_an_unknown_attribute() {
    let (engine, _dir) = fixture().await;
    let tables = ch::catalog_tables(&engine, "default");
    let resolver = ch::MapResolver::new(&tables);

    let error =
        plan_with(&engine, &resolver, "SELECT dictGet('dsrc', 'name', 1) FROM dsrc").unwrap_err();
    assert_eq!(error.code, 48, "{error}");
    assert!(error.message.contains("dsrc"), "{}", error.message);

    let error = plan_with(&engine, &resolver, "SELECT dictGet('d', 'ghost', 1) FROM dsrc")
        .unwrap_err();
    assert_eq!(error.code, 36, "{error}");
    assert!(error.message.contains("ghost"), "{}", error.message);

    let error = plan_with(&engine, &resolver, "SELECT dictGet('d', 'name', 'not-a-key') FROM dsrc")
        .unwrap_err();
    assert_eq!(error.code, 53, "{error}");
}

/// T196: a dictionary read needs a grant on both the dictionary and its source,
/// and a dictionary in another namespace never leaks into this one (`497`).
#[tokio::test]
async fn dictionary_reads_are_authorized_per_dictionary_and_tenant() {
    let (engine, _dir) = fixture().await;
    let tables = ch::catalog_tables(&engine, "default");

    let bob = ch::MapResolver::new(&tables)
        .with_principal("bob")
        .with_identity("bob")
        .grant("bob", "default", "d")
        .grant("bob", "default", "dsrc");
    let plan =
        plan_with(&engine, &bob, "SELECT dictGet('d', 'name', 1) FROM dsrc LIMIT 1").unwrap();
    assert_eq!(
        one(&ch::run(&engine, plan).await.unwrap()),
        LiteralValue::String("one".into())
    );

    // The dictionary grant alone is not enough: the declared source is read
    // under the caller's identity as well.
    let carol = ch::MapResolver::new(&tables)
        .with_principal("carol")
        .with_identity("carol")
        .grant("carol", "default", "d");
    let error = plan_with(
        &engine,
        &carol,
        "SELECT dictGet('d', 'name', 1) FROM dsrc LIMIT 1",
    )
    .unwrap_err();
    assert_eq!(error.code, 497, "{error}");
    assert!(error.message.contains("default.dsrc"), "{}", error.message);

    // The same dictionary descriptor under another namespace is refused.
    let mut foreign = tables.clone();
    for table in &mut foreign {
        if table.name == "d" {
            table.namespace = "other".into();
        }
    }
    let resolver = ch::MapResolver::new(&foreign);
    let error = plan_with(&engine, &resolver, "SELECT dictGet('d', 'name', 1) FROM dsrc").unwrap_err();
    assert_eq!(error.code, 497, "{error}");
    assert!(error.message.contains("default.d"), "{}", error.message);
}

/// T196: a single-descriptor bind has no dictionary catalog, so it keeps
/// refusing by name instead of inventing an empty dictionary.
#[test]
fn single_descriptor_bind_refuses_dictionary_functions() {
    let error = ch::bind("SELECT dictGet('d', 'v') FROM t").unwrap_err();
    assert_eq!(error.code, 46, "{error}");
    assert!(error.message.contains("dictGet"), "{}", error.message);
}
