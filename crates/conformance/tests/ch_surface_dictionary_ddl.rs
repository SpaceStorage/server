//! `025` T195 gate: `DICTIONARY` source/layout/key/attributes/lifetime are
//! validated at DDL, an unsupported source or layout is refused by its own name,
//! and no silent layout substitution ever happens (`FR-CH-159/160/161`).
//!
//! The successful path creates a real catalog object, loads the declared source
//! once, and surfaces it in `system.tables` and `system.dictionaries`.

#![cfg(feature = "ch-surface")]

mod support;

use support::ch;

use std::sync::Arc;

use spacestorage_columnar::engine::ColumnarEngine;
use spacestorage_columnar::system;
use spacestorage_query::columnar_ir::{ColumnarTableInfo, SystemTable};
use spacestorage_query::dictionary::{
    DictionaryLayout, DICTIONARY_ENGINE, DICT_DEFINITION_KEY,
};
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

fn plan_dictionary(
    engine: &Arc<ColumnarEngine>,
    sql: &str,
) -> Result<spacestorage_query::relational::RelationalPlan, spacestorage_chsql::ClickHouseError> {
    let tables = ch::catalog_tables(engine, "default");
    let resolver = ch::MapResolver::new(&tables);
    ch::plan_with_resolver(sql, &resolver, "default", "default")
}

async fn create_dictionary(engine: &Arc<ColumnarEngine>, sql: &str) {
    let plan = plan_dictionary(engine, sql).unwrap();
    ch::run(engine, plan).await.unwrap();
}

async fn system_rows(
    engine: &Arc<ColumnarEngine>,
    table: SystemTable,
    sql: &str,
) -> Vec<Vec<LiteralValue>> {
    let descriptor = system::descriptor(table);
    let plan = ch::plan_for(sql, &descriptor, "default", "system").unwrap();
    ch::result_rows(&ch::run(engine, plan).await.unwrap())
}

fn text(row: &[LiteralValue], position: usize) -> &str {
    match row.get(position) {
        Some(LiteralValue::String(value)) => value,
        other => panic!("cell {position} is not a String: {other:?}"),
    }
}

const DICTIONARY_SQL: &str = "CREATE DICTIONARY d (\
    id UInt64, name String DEFAULT 'unknown', parent UInt64 HIERARCHICAL\
) PRIMARY KEY id \
SOURCE(CLICKHOUSE(TABLE 'default.dsrc')) \
LAYOUT(FLAT()) LIFETIME(MIN 1 MAX 2)";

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
    (engine, dir)
}

/// T195: the validated definition is stored on a real catalog object and the
/// first load makes it visible in both system tables.
#[tokio::test]
async fn dictionary_ddl_stores_the_definition_and_loads_the_source() {
    let (engine, _dir) = fixture().await;
    create_dictionary(&engine, DICTIONARY_SQL).await;

    let dictionary = engine
        .catalog()
        .lookup("default", Some("default"), "d")
        .unwrap();
    assert_eq!(dictionary.engine, DICTIONARY_ENGINE);
    assert!(!dictionary
        .settings
        .get(DICT_DEFINITION_KEY)
        .unwrap()
        .is_empty());
    let definition = dictionary.dictionary_definition().unwrap();
    assert_eq!(definition.primary_key, "id");
    assert_eq!(definition.source.database, "default");
    assert_eq!(definition.source.table, "dsrc");
    assert_eq!(definition.layout, DictionaryLayout::Flat);
    assert_eq!(definition.lifetime.min_seconds, 1);
    assert_eq!(definition.lifetime.max_seconds, 2);
    assert_eq!(
        definition
            .attributes
            .iter()
            .map(|attribute| attribute.name.as_str())
            .collect::<Vec<_>>(),
        vec!["name", "parent"]
    );
    assert_eq!(
        dictionary
            .columns
            .iter()
            .map(|column| column.name.as_str())
            .collect::<Vec<_>>(),
        vec!["id", "name", "parent"]
    );
    assert!(
        dictionary.create_query.starts_with("CREATE DICTIONARY default.d"),
        "{}",
        dictionary.create_query
    );

    let status = dictionary.dictionary_status();
    assert!(status.last_success_ms.is_some(), "{status:?}");
    assert_eq!(status.elements, 3);
    assert_eq!(status.last_error, None);

    let tables = system_rows(
        &engine,
        SystemTable::Tables,
        "SELECT name, engine FROM system.tables WHERE name = 'd'",
    )
    .await;
    assert_eq!(tables.len(), 1, "{tables:?}");
    assert_eq!(text(&tables[0], 0), "d");
    assert_eq!(text(&tables[0], 1), DICTIONARY_ENGINE);

    let rows = system_rows(
        &engine,
        SystemTable::Dictionaries,
        "SELECT name, status, key_names, attribute_names, source, layout, \
         lifetime_min, lifetime_max, element_count \
         FROM system.dictionaries WHERE name = 'd'",
    )
    .await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let row = &rows[0];
    assert_eq!(text(row, 0), "d");
    assert_eq!(text(row, 1), "loaded");
    assert_eq!(text(row, 2), "id");
    assert_eq!(text(row, 3), "name, parent");
    assert_eq!(text(row, 4), "default.dsrc");
    assert_eq!(text(row, 5), "Flat");
    assert_eq!(row[6], LiteralValue::UInt(1));
    assert_eq!(row[7], LiteralValue::UInt(2));
    assert_eq!(row[8], LiteralValue::UInt(3));
}

/// T195: every unimplemented source and layout is refused by name; the binder
/// never substitutes a supported layout or opens another source.
#[tokio::test]
async fn unsupported_sources_and_layouts_are_refused_by_name() {
    let (engine, _dir) = fixture().await;

    let error = plan_dictionary(
        &engine,
        "CREATE DICTIONARY d (id UInt64) PRIMARY KEY id \
         SOURCE(CLICKHOUSE(TABLE 'default.dsrc')) LAYOUT(HASHED()) LIFETIME(1)",
    )
    .unwrap_err();
    assert_eq!(error.code, 48, "{error}");
    assert!(error.message.contains("HASHED"), "{}", error.message);

    let error = plan_dictionary(
        &engine,
        "CREATE DICTIONARY d (id UInt64) PRIMARY KEY id \
         SOURCE(MYSQL(HOST 'db.invalid' TABLE 't')) LAYOUT(FLAT()) LIFETIME(1)",
    )
    .unwrap_err();
    assert_eq!(error.code, 48, "{error}");
    assert!(error.message.contains("MYSQL"), "{}", error.message);

    let error = plan_dictionary(
        &engine,
        "CREATE DICTIONARY d (id UInt64) PRIMARY KEY id \
         SOURCE(CLICKHOUSE(TABLE 'default.missing')) LAYOUT(FLAT()) LIFETIME(1)",
    )
    .unwrap_err();
    assert_eq!(error.code, 60, "{error}");
    assert!(error.message.contains("missing"), "{}", error.message);

    // A remote source option is refused by name before any connection.
    let error = plan_dictionary(
        &engine,
        "CREATE DICTIONARY d (id UInt64) PRIMARY KEY id \
         SOURCE(CLICKHOUSE(HOST 'localhost' TABLE 'default.dsrc')) \
         LAYOUT(FLAT()) LIFETIME(1)",
    )
    .unwrap_err();
    assert_eq!(error.code, 48, "{error}");
    assert!(error.message.contains("HOST"), "{}", error.message);
}

/// T195: key and attribute declarations are checked against the live source;
/// a missing or incompatible column is refused instead of defaulted.
#[tokio::test]
async fn key_and_attributes_are_validated_against_the_source() {
    let (engine, _dir) = fixture().await;

    let error = plan_dictionary(
        &engine,
        "CREATE DICTIONARY d (id UInt64, ghost String) PRIMARY KEY id \
         SOURCE(CLICKHOUSE(TABLE 'default.dsrc')) LAYOUT(FLAT()) LIFETIME(1)",
    )
    .unwrap_err();
    assert_eq!(error.code, 36, "{error}");
    assert!(error.message.contains("ghost"), "{}", error.message);

    let error = plan_dictionary(
        &engine,
        "CREATE DICTIONARY d (id UInt64, parent String) PRIMARY KEY id \
         SOURCE(CLICKHOUSE(TABLE 'default.dsrc')) LAYOUT(FLAT()) LIFETIME(1)",
    )
    .unwrap_err();
    assert_eq!(error.code, 53, "{error}");
    assert!(error.message.contains("parent"), "{}", error.message);

    let error = plan_dictionary(
        &engine,
        "CREATE DICTIONARY d (id UInt64) PRIMARY KEY missing \
         SOURCE(CLICKHOUSE(TABLE 'default.dsrc')) LAYOUT(FLAT()) LIFETIME(1)",
    )
    .unwrap_err();
    assert_eq!(error.code, 36, "{error}");
    assert!(error.message.contains("missing"), "{}", error.message);

    let error = plan_dictionary(
        &engine,
        "CREATE DICTIONARY d (id UInt64, id String) PRIMARY KEY id \
         SOURCE(CLICKHOUSE(TABLE 'default.dsrc')) LAYOUT(FLAT()) LIFETIME(1)",
    )
    .unwrap_err();
    assert_eq!(error.code, 36, "{error}");
    assert!(error.message.contains("id"), "{}", error.message);

    let error = plan_dictionary(
        &engine,
        "CREATE DICTIONARY d (id UInt64, parent UInt64 HIERARCHICAL, \
         name String HIERARCHICAL) PRIMARY KEY id \
         SOURCE(CLICKHOUSE(TABLE 'default.dsrc')) LAYOUT(FLAT()) LIFETIME(1)",
    )
    .unwrap_err();
    assert_eq!(error.code, 36, "{error}");
    assert!(
        error.message.to_ascii_lowercase().contains("hierarchical"),
        "{}",
        error.message
    );
}

/// T195: a dictionary whose key type `FLAT()` cannot index is refused by name.
#[tokio::test]
async fn unsupported_flat_key_type_is_refused_by_name() {
    let (engine, _dir) = ch::open_engine().await;
    create_table(
        &engine,
        "CREATE TABLE fsrc (f Float64, name String) ENGINE = MergeTree() ORDER BY name",
        "fsrc",
    )
    .await;

    let error = plan_dictionary(
        &engine,
        "CREATE DICTIONARY d (f Float64, name String) PRIMARY KEY f \
         SOURCE(CLICKHOUSE(TABLE 'default.fsrc')) LAYOUT(FLAT()) LIFETIME(1)",
    )
    .unwrap_err();
    assert_eq!(error.code, 48, "{error}");
    assert!(error.message.contains("float64"), "{}", error.message);
}

/// T195: a duplicate `CREATE` is `57`; `IF NOT EXISTS` succeeds without a second
/// load and never replaces the live definition.
#[tokio::test]
async fn duplicate_create_is_57_and_if_not_exists_is_idempotent() {
    let (engine, _dir) = fixture().await;
    create_dictionary(&engine, DICTIONARY_SQL).await;
    let first = engine
        .catalog()
        .lookup("default", Some("default"), "d")
        .unwrap();

    let plan = plan_dictionary(
        &engine,
        &DICTIONARY_SQL.replace("CREATE DICTIONARY d", "CREATE DICTIONARY IF NOT EXISTS d"),
    )
    .unwrap();
    ch::run(&engine, plan).await.unwrap();
    let same = engine
        .catalog()
        .lookup("default", Some("default"), "d")
        .unwrap();
    assert_eq!(same.table_id, first.table_id);
    assert_eq!(same.schema_version, first.schema_version);

    let plan = plan_dictionary(&engine, DICTIONARY_SQL).unwrap();
    let error = ch::run(&engine, plan).await.unwrap_err();
    assert!(
        format!("{error:?}").contains("clickhouse_code=57"),
        "{error:?}"
    );
}
