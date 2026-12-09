//! T013: semantic-analysis matrix (`contracts/chsql-ast.md` §5).

use spacestorage_chsql::parse;
use spacestorage_chsql::refusal::{
    BAD_ARGUMENTS, TYPE_MISMATCH, UNKNOWN_DATABASE, UNKNOWN_IDENTIFIER, UNKNOWN_TABLE,
};
use spacestorage_chsql::sema::{self, BoundStatement};
use spacestorage_query::columnar_ir::{
    ColumnDef, ColumnarTableInfo, PartitionSpec, TableSource,
};
use spacestorage_types::ValueDomain;
use uuid::Uuid;

fn column(name: &str, ordinal: u16, domain: ValueDomain, default: Option<&str>) -> ColumnDef {
    ColumnDef {
        name: name.into(),
        ordinal,
        domain,
        nullable: false,
        default: default.map(str::to_string),
        comment: None,
        codec: None,
    }
}

fn descriptor(name: &str) -> ColumnarTableInfo {
    ColumnarTableInfo {
        table_id: Uuid::nil(),
        namespace: "default".into(),
        database: "default".into(),
        name: name.into(),
        engine: "MergeTree".into(),
        columns: vec![
            column("d", 0, ValueDomain::Date, None),
            column("id", 1, ValueDomain::Uint64, None),
            column("s", 2, ValueDomain::Utf8, None),
            column("i8", 3, ValueDomain::Int8, None),
            column("i16", 4, ValueDomain::Int16, None),
            column("i32", 5, ValueDomain::Int32, None),
            column("i64", 6, ValueDomain::Int64, None),
            column("u8", 7, ValueDomain::Uint8, None),
            column("u16", 8, ValueDomain::Uint16, None),
            column("u32", 9, ValueDomain::Uint32, None),
            column("u64", 10, ValueDomain::Uint64, None),
            column("f", 11, ValueDomain::Float64, None),
            column("fixed", 12, ValueDomain::FixedString { len: 4 }, None),
        ],
        order_by: vec!["d".into(), "id".into()],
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
            table: name.into(),
        },
    }
}

fn single(column: ColumnDef) -> ColumnarTableInfo {
    let mut info = descriptor("t");
    info.order_by = vec![column.name.clone()];
    info.primary_key.clear();
    info.partition_by = PartitionSpec::None;
    info.columns = vec![column];
    info
}

fn bind(sql: &str, descriptor: &ColumnarTableInfo) -> Result<BoundStatement, spacestorage_chsql::ClickHouseError> {
    let parsed = parse(sql)?;
    sema::bind(&parsed, descriptor, "default", "default")
}

fn refuse(sql: &str, descriptor: &ColumnarTableInfo, code: u32, needle: &str) {
    let error = bind(sql, descriptor).expect_err(sql);
    assert_eq!(error.code, code, "{sql}: {error}");
    assert!(
        error.message.to_lowercase().contains(&needle.to_lowercase()),
        "{sql}: {:?} does not name {needle:?}",
        error.message
    );
}

#[test]
fn sema_matrix() {
    let t = descriptor("t");

    // A few accepted statements, including FixedString zero padding.
    bind("SELECT * FROM t WHERE d >= '2026-01-01' ORDER BY id", &t).unwrap();
    // An INSERT column list may omit only defaulted columns, so the accepted
    // case uses a descriptor where the list covers every column.
    let mut insertable = descriptor("t");
    insertable.columns = vec![
        column("d", 0, ValueDomain::Date, None),
        column("id", 1, ValueDomain::Uint64, None),
    ];
    bind(
        "INSERT INTO t (d, id) VALUES ('2026-01-01', 1)",
        &insertable,
    )
    .unwrap();
    let fixed = single(column("fixed", 0, ValueDomain::FixedString { len: 4 }, None));
    let padded = bind("INSERT INTO t (fixed) VALUES ('abc')", &fixed).unwrap();
    assert!(matches!(
        padded.kind,
        spacestorage_chsql::sema::BoundKind::Insert { .. }
    ));

    // T234: `select_sequential_consistency` is the quorum alias in numeric,
    // boolean and string forms; an unknown value stays `36`.
    for (sql, expected) in [
        (
            "SELECT * FROM t SETTINGS select_sequential_consistency = 1",
            "quorum",
        ),
        (
            "SELECT * FROM t SETTINGS select_sequential_consistency = true",
            "quorum",
        ),
        (
            "SELECT * FROM t SETTINGS select_sequential_consistency = 'quorum'",
            "quorum",
        ),
        (
            "SELECT * FROM t SETTINGS select_sequential_consistency = 0",
            "local",
        ),
        (
            "SELECT * FROM t SETTINGS select_sequential_consistency = false",
            "local",
        ),
    ] {
        let bound = bind(sql, &t).unwrap();
        let spacestorage_chsql::sema::BoundKind::Select(select) = bound.kind else {
            panic!("{sql}: expected a select");
        };
        assert_eq!(
            select
                .settings
                .get("spacestorage_read_consistency")
                .map(String::as_str),
            Some(expected),
            "{sql}"
        );
    }
    refuse(
        "SELECT * FROM t SETTINGS select_sequential_consistency = 'eventual'",
        &t,
        BAD_ARGUMENTS,
        "eventual",
    );

    // Name resolution.
    refuse("SELECT nope FROM t", &t, UNKNOWN_IDENTIFIER, "nope");
    refuse("SELECT * FROM other", &t, UNKNOWN_TABLE, "other");
    refuse("SELECT * FROM other.t", &t, UNKNOWN_DATABASE, "other");

    // Incompatible comparison: Date against an integer.
    refuse("SELECT * FROM t WHERE d = 1", &t, TYPE_MISMATCH, "date");

    // Every integer domain refuses MIN-1 / MAX+1.
    let overflow_cases = [
        ("i8", "-129", "128"),
        ("i16", "-32769", "32768"),
        ("i32", "-2147483649", "2147483648"),
        ("i64", "-9223372036854775809", "9223372036854775808"),
        ("u8", "-1", "256"),
        ("u16", "-1", "65536"),
        ("u32", "-1", "4294967296"),
        ("u64", "-1", "18446744073709551616"),
    ];
    for (column_name, low, high) in overflow_cases {
        let domain = match column_name {
            "i8" => ValueDomain::Int8,
            "i16" => ValueDomain::Int16,
            "i32" => ValueDomain::Int32,
            "i64" => ValueDomain::Int64,
            "u8" => ValueDomain::Uint8,
            "u16" => ValueDomain::Uint16,
            "u32" => ValueDomain::Uint32,
            _ => ValueDomain::Uint64,
        };
        let info = single(column(column_name, 0, domain, None));
        for value in [low, high] {
            refuse(
                &format!("INSERT INTO t ({column_name}) VALUES ({value})"),
                &info,
                BAD_ARGUMENTS,
                "does not fit",
            );
        }
        // The boundary itself is accepted.
        bind(
            &format!(
                "INSERT INTO t ({column_name}) VALUES ({})",
                if column_name.starts_with('u') { "0" } else { "-1" }
            ),
            &info,
        )
        .unwrap();
    }

    // FixedString overflow.
    refuse(
        "INSERT INTO t (fixed) VALUES ('abcde')",
        &fixed,
        BAD_ARGUMENTS,
        "FixedString",
    );

    // DDL guards. The descriptor only supplies the table identity.
    refuse(
        "CREATE TABLE t (f Float64) ENGINE = MergeTree() ORDER BY f",
        &t,
        BAD_ARGUMENTS,
        "Float64",
    );
    refuse(
        "CREATE TABLE t (f Float64) ENGINE = MergeTree() ORDER BY f PRIMARY KEY (f)",
        &t,
        BAD_ARGUMENTS,
        "Float64",
    );
    refuse(
        "CREATE TABLE t (s String) ENGINE = MergeTree() PARTITION BY toYYYYMM(s) ORDER BY s",
        &t,
        TYPE_MISMATCH,
        "PARTITION BY",
    );
    refuse(
        "CREATE TABLE t (a UInt64, a String) ENGINE = MergeTree() ORDER BY a",
        &t,
        BAD_ARGUMENTS,
        "duplicate column",
    );
    refuse(
        "CREATE TABLE t (a UInt64, b UInt64) ENGINE = MergeTree() ORDER BY a PRIMARY KEY (b)",
        &t,
        BAD_ARGUMENTS,
        "PRIMARY KEY",
    );

    // INSERT column rules.
    refuse(
        "INSERT INTO t (d) VALUES ('2026-01-01')",
        &t,
        BAD_ARGUMENTS,
        "id",
    );
    refuse(
        "INSERT INTO t (d, d) VALUES ('2026-01-01', '2026-01-02')",
        &t,
        BAD_ARGUMENTS,
        "twice",
    );

    // LIMIT/OFFSET and settings.
    refuse("SELECT * FROM t OFFSET 1", &t, BAD_ARGUMENTS, "OFFSET");
    refuse(
        "SELECT * FROM t SETTINGS index_granularity = 0",
        &t,
        BAD_ARGUMENTS,
        "index_granularity",
    );
    refuse(
        "SELECT * FROM t SETTINGS spacestorage_read_consistency = 'stale'",
        &t,
        BAD_ARGUMENTS,
        "stale",
    );
}
