//! `025` T167 gate: bounded `JSON`, `Variant` and `Dynamic` as one declared type
//! (`FR-CH-053/172`), carried through DDL, parts, merges, `DESCRIBE`,
//! `system.columns`, `system.tables`, `system.settings` and formats.

mod support;

use support::ch;

use spacestorage_columnar::format::{FormatConfig, FormatKind, encode_to_vec};
use spacestorage_query::CancelToken;
use spacestorage_query::capability::ColumnarResult;
use spacestorage_query::columnar_ir::ColumnarTableInfo;
use spacestorage_query::relational::LiteralValue;
use spacestorage_query::columnar_ir::SystemTable;
use spacestorage_types::ValueDomain;

async fn create(
    engine: &spacestorage_columnar::engine::ColumnarEngine,
    sql: &str,
) -> ColumnarTableInfo {
    create_named(engine, "t", sql).await
}

async fn create_named(
    engine: &spacestorage_columnar::engine::ColumnarEngine,
    name: &str,
    sql: &str,
) -> ColumnarTableInfo {
    ch::run(
        engine,
        ch::plan_for(sql, &ch::stub(name), "default", "default").unwrap(),
    )
    .await
    .unwrap();
    engine
        .catalog()
        .lookup("default", Some("default"), name)
        .unwrap()
}

async fn insert(
    engine: &spacestorage_columnar::engine::ColumnarEngine,
    descriptor: &ColumnarTableInfo,
    sql: &str,
) {
    ch::run(
        engine,
        ch::plan_for(sql, descriptor, "default", "default").unwrap(),
    )
    .await
    .unwrap();
}

async fn select(
    engine: &spacestorage_columnar::engine::ColumnarEngine,
    descriptor: &ColumnarTableInfo,
    sql: &str,
) -> ColumnarResult {
    ch::run(
        engine,
        ch::plan_for(sql, descriptor, "default", "default").unwrap(),
    )
    .await
    .unwrap()
}

async fn select_system(
    engine: &spacestorage_columnar::engine::ColumnarEngine,
    table: SystemTable,
    sql: &str,
) -> ColumnarResult {
    let descriptor = spacestorage_columnar::system::descriptor(table);
    ch::run(
        engine,
        ch::plan_for(sql, &descriptor, "default", "system").unwrap(),
    )
    .await
    .unwrap()
}

fn encode_format(result: &ColumnarResult, kind: FormatKind) -> Vec<u8> {
    encode_to_vec(result, kind, &FormatConfig::default(), &CancelToken::new()).unwrap()
}

const TYPED_DDL: &str = "CREATE TABLE t (\
    id UInt64, \
    j JSON(max_dynamic_paths=8, max_dynamic_types=8, max_dynamic_depth=8, a UInt32, b String), \
    v Variant(UInt8, String), \
    d Dynamic(max_types=4), \
    dd Dynamic\
) ENGINE = MergeTree() ORDER BY id";

/// T167/FR-CH-053: `DESCRIBE`, `system.columns` and `system.tables` spell every
/// declared bound and typed path; `system.settings` lists the defaults.
#[tokio::test]
async fn declared_bounds_are_visible_everywhere() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(&engine, TYPED_DDL).await;

    let expected = [
        ("id", "UInt64"),
        (
            "j",
            "JSON(max_dynamic_paths=8, max_dynamic_types=8, max_dynamic_depth=8, a UInt32, b String)",
        ),
        ("v", "Variant(UInt8, String)"),
        ("d", "Dynamic(max_types=4)"),
        ("dd", "Dynamic"),
    ];

    let described = select(&engine, &descriptor, "DESCRIBE t").await;
    let rows = ch::result_rows(&described);
    for (position, (name, ty)) in expected.iter().enumerate() {
        assert_eq!(rows[position][0], LiteralValue::String((*name).into()));
        assert_eq!(rows[position][1], LiteralValue::String((*ty).into()));
    }

    let columns = select_system(
        &engine,
        SystemTable::Columns,
        "SELECT name, type FROM system.columns WHERE table = 't' ORDER BY position",
    )
    .await;
    let rows = ch::result_rows(&columns);
    for (position, (name, ty)) in expected.iter().enumerate() {
        assert_eq!(rows[position][0], LiteralValue::String((*name).into()));
        assert_eq!(rows[position][1], LiteralValue::String((*ty).into()));
    }

    let tables = select_system(
        &engine,
        SystemTable::Tables,
        "SELECT create_table_query FROM system.tables WHERE name = 't'",
    )
    .await;
    let rows = ch::result_rows(&tables);
    let LiteralValue::String(query) = &rows[0][0] else {
        panic!("create_table_query is not a string: {:?}", rows[0][0]);
    };
    assert!(query.contains("max_dynamic_paths=8"), "{query}");
    assert!(query.contains("Variant(UInt8, String)"), "{query}");
    assert!(query.contains("Dynamic(max_types=4)"), "{query}");

    let settings = select_system(
        &engine,
        SystemTable::Settings,
        "SELECT name, value FROM system.settings ORDER BY name",
    )
    .await;
    let rows = ch::result_rows(&settings);
    let names: Vec<String> = rows
        .iter()
        .map(|row| match &row[0] {
            LiteralValue::String(name) => name.clone(),
            other => panic!("setting name is not a string: {other:?}"),
        })
        .collect();
    assert!(names.contains(&"spacestorage_json_max_dynamic_paths".to_string()));
    assert!(names.contains(&"spacestorage_json_max_dynamic_types".to_string()));
    assert!(names.contains(&"spacestorage_json_max_dynamic_depth".to_string()));
    assert!(names.contains(&"spacestorage_variant_max_types".to_string()));
    assert!(names.contains(&"spacestorage_dynamic_max_types".to_string()));
}

/// T167/FR-CH-053: a `JSON` document keeps its native JSON types through insert,
/// part, select and `JSONEachRow`; typed paths are coerced, other paths stay
/// dynamic.
#[tokio::test]
async fn json_documents_and_typed_paths_round_trip() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(&engine, TYPED_DDL).await;
    insert(
        &engine,
        &descriptor,
        "INSERT INTO t VALUES \
         (1, '{\"a\": 7, \"b\": \"x\", \"nested\": {\"k\": true}}', 42, 1, 1), \
         (2, '{\"a\": 8, \"tags\": [\"p\", \"q\"]}', 'hello', 'text', 'text')",
    )
    .await;

    let result = select(&engine, &descriptor, "SELECT id, j, v, d, dd FROM t ORDER BY id").await;
    let rows = ch::result_rows(&result);
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0][1],
        LiteralValue::Json(serde_json::json!({"a": 7, "b": "x", "nested": {"k": true}}))
    );
    assert_eq!(
        rows[1][1],
        LiteralValue::Json(serde_json::json!({"a": 8, "tags": ["p", "q"]}))
    );
    assert_eq!(
        rows[0][2],
        LiteralValue::Variant {
            type_name: "UInt8".into(),
            value: Box::new(LiteralValue::UInt(42)),
        }
    );
    assert_eq!(
        rows[1][2],
        LiteralValue::Variant {
            type_name: "String".into(),
            value: Box::new(LiteralValue::String("hello".into())),
        }
    );
    assert_eq!(
        rows[0][3],
        LiteralValue::Dynamic {
            type_name: "Int64".into(),
            value: Box::new(LiteralValue::Int(1)),
        }
    );
    assert_eq!(
        rows[1][3],
        LiteralValue::Dynamic {
            type_name: "String".into(),
            value: Box::new(LiteralValue::String("text".into())),
        }
    );

    let columns = ch::result_columns(&result);
    assert!(matches!(
        columns[1].1,
        ValueDomain::Json {
            max_dynamic_paths: 8,
            max_dynamic_types: 8,
            max_dynamic_depth: 8,
            ..
        }
    ));

    // JSONEachRow writes the document as JSON, not as a quoted String.
    let json = encode_format(&result, FormatKind::JsonEachRow);
    let text = String::from_utf8(json).unwrap();
    let first: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    assert_eq!(first["j"]["a"], serde_json::json!(7));
    assert_eq!(first["j"]["nested"]["k"], serde_json::json!(true));
    assert_eq!(first["v"], serde_json::json!(42));
}

/// T167/FR-CH-053/172: each declared budget refuses an over-bound write with
/// `36` naming the budget; the document is never truncated or stringified.
#[tokio::test]
async fn json_budget_overruns_are_named_refusals() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, j JSON(max_dynamic_paths=1, max_dynamic_types=2, \
         max_dynamic_depth=2)) ENGINE = MergeTree() ORDER BY id",
    )
    .await;

    for (value, needle) in [
        ("{\"x\": 1, \"y\": 2}", "max_dynamic_paths"),
        ("{\"x\": [1, \"s\"]}", "max_dynamic_types"),
        ("{\"x\": {\"y\": {\"z\": 1}}}", "max_dynamic_depth"),
    ] {
        let sql = format!("INSERT INTO t VALUES (1, '{value}')");
        let error = ch::plan_for(&sql, &descriptor, "default", "default").unwrap_err();
        assert_eq!(error.code, 36, "{sql}: {error}");
        assert!(
            error.message.contains(needle),
            "{sql}: {:?} does not name {needle}",
            error.message
        );
    }

    // A document inside every budget still stores intact.
    insert(&engine, &descriptor, "INSERT INTO t VALUES (1, '{\"x\": 1}')").await;
    assert_eq!(
        ch::result_rows(&select(&engine, &descriptor, "SELECT j FROM t").await),
        vec![vec![LiteralValue::Json(serde_json::json!({"x": 1}))]]
    );
}

/// T167/FR-CH-053: `Variant` stores the matching alternative, refuses a value
/// that matches none, and `Dynamic` enforces its declared type-count bound on a
/// write instead of re-tagging or dropping values.
#[tokio::test]
async fn variant_and_dynamic_bounds_refuse_unlisted_values() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(&engine, TYPED_DDL).await;

    let error = ch::plan_for(
        "INSERT INTO t VALUES (1, '{}', 3.5, 1, 1)",
        &descriptor,
        "default",
        "default",
    )
    .unwrap_err();
    assert_eq!(error.code, 36, "{error}");
    assert!(
        error.message.contains("Variant") || error.message.contains("Float64"),
        "{:?}",
        error.message
    );

    let dynamic = create_named(
        &engine,
        "td",
        "CREATE TABLE td (id UInt64, d Dynamic(max_types=1)) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    let error = ch::run(
        &engine,
        ch::plan_for(
            "INSERT INTO td VALUES (1, 1), (2, 'text')",
            &dynamic,
            "default",
            "default",
        )
        .unwrap(),
    )
    .await
    .unwrap_err();
    let text = format!("{error:?}");
    assert!(text.contains("36") || text.contains("bad_argument"), "{text}");
    assert!(text.contains("max_types"), "{text}");

    insert(&engine, &dynamic, "INSERT INTO td VALUES (1, 1), (2, 2)").await;
    assert_eq!(
        ch::result_rows(&select(&engine, &dynamic, "SELECT d FROM td ORDER BY id").await),
        vec![
            vec![LiteralValue::Dynamic {
                type_name: "Int64".into(),
                value: Box::new(LiteralValue::Int(1)),
            }],
            vec![LiteralValue::Dynamic {
                type_name: "Int64".into(),
                value: Box::new(LiteralValue::Int(2)),
            }],
        ]
    );
}

/// T167/FR-CH-053/059: a merge and a reopened engine keep the same documents,
/// variant tags and dynamic tags.
#[tokio::test]
async fn merge_and_reopen_keep_documents_and_tags() {
    let (engine, dir) = ch::open_engine().await;
    let descriptor = create(&engine, TYPED_DDL).await;
    insert(
        &engine,
        &descriptor,
        "INSERT INTO t VALUES (1, '{\"a\": 1}', 7, 1, 1), \
         (2, '{\"a\": 2, \"b\": \"y\"}', 'z', 'q', 'text')",
    )
    .await;
    let _ = engine.merge_once("default", "t").await.unwrap();

    let root = dir.path().to_path_buf();
    drop(engine);
    let reopened = spacestorage_columnar::engine::ColumnarEngine::open(
        root,
        spacestorage_columnar::engine::ColumnarEngineConfig::default(),
    )
    .await
    .unwrap();
    let descriptor = reopened
        .catalog()
        .lookup("default", Some("default"), "t")
        .unwrap();
    let rows = ch::result_rows(
        &select(
            &reopened,
            &descriptor,
            "SELECT id, j, v, d, dd FROM t ORDER BY id",
        )
        .await,
    );
    assert_eq!(
        rows[0][1],
        LiteralValue::Json(serde_json::json!({"a": 1}))
    );
    assert_eq!(
        rows[1][1],
        LiteralValue::Json(serde_json::json!({"a": 2, "b": "y"}))
    );
    assert_eq!(
        rows[1][2],
        LiteralValue::Variant {
            type_name: "String".into(),
            value: Box::new(LiteralValue::String("z".into())),
        }
    );
    assert_eq!(
        rows[1][4],
        LiteralValue::Dynamic {
            type_name: "String".into(),
            value: Box::new(LiteralValue::String("text".into())),
        }
    );
}
