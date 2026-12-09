//! `025` W0: the refusal matrix from `contracts/wire-refusals.md` §8.
//!
//! One row per surface. The front-end rows run through `chsql::parse`/`sema`;
//! the executor rows (admission/quota/RBAC/memory/space) are pinned to the one
//! code/name table the transports share, because their refusal is raised by the
//! engine, not the front end. That split is stated per row, never faked.

mod support;

use spacestorage_chsql::refusal::{
    ACCESS_DENIED, BAD_ARGUMENTS, CODE_TABLE, MEMORY_LIMIT_EXCEEDED, NOT_ENOUGH_SPACE,
    NOT_IMPLEMENTED, QUOTA_EXCEEDED, TIMEOUT_EXCEEDED, TOO_MANY_SIMULTANEOUS_QUERIES,
    UNKNOWN_FUNCTION,
};
use spacestorage_chsql::parse;

/// A parser-level refusal: statement text, code and the identifier the message
/// must name.
const PARSE_ROWS: &[(&str, &str, u32, &str)] = &[
    // `025` T257 implemented TRUNCATE, so the statement surface keeps a row
    // with a verb that is still refused by name.
    ("statement", "KILL QUERY WHERE 1", NOT_IMPLEMENTED, "KILL"),
    (
        "partition helper",
        "SELECT dictGet('d', 'v') FROM t",
        UNKNOWN_FUNCTION,
        "dictGet",
    ),
    (
        "table function",
        "SELECT * FROM url('http://example.invalid')",
        NOT_IMPLEMENTED,
        "url",
    ),
    (
        "output redirect",
        "SELECT * FROM t INTO OUTFILE 'x'",
        NOT_IMPLEMENTED,
        "INTO",
    ),
    (
        "operator",
        "SELECT a FROM t WHERE a LIKE 'x'",
        NOT_IMPLEMENTED,
        "LIKE",
    ),
    (
        // `025` T168 implements AggregateFunction; a type outside the inventory
        // keeps the surface refused by name.
        "type",
        "CREATE TABLE t (a Interval) ENGINE = MergeTree() ORDER BY a",
        NOT_IMPLEMENTED,
        "Interval",
    ),
    (
        // `Replicated*` left this row in `025` W4 (`T183`): the family is a
        // real engine now, so an engine the product still does not build keeps
        // the parser-level refusal covered.
        "engine",
        "CREATE TABLE t (a UInt64) ENGINE = Kafka() ORDER BY a",
        NOT_IMPLEMENTED,
        "Kafka",
    ),
    (
        "DDL clause",
        "CREATE TABLE t (a UInt64) ENGINE = MergeTree() ORDER BY a SETTINGS index_granularity = 8192 PROJECTION p (SELECT a)",
        NOT_IMPLEMENTED,
        "PROJECTION",
    ),
    (
        "DDL setting",
        "CREATE TABLE t (a UInt64) ENGINE = MergeTree() ORDER BY a SETTINGS storage_policy = 'x'",
        BAD_ARGUMENTS,
        "storage_policy",
    ),
    (
        "multi-statement",
        "SELECT a FROM t; SELECT a FROM t",
        NOT_IMPLEMENTED,
        "multi-statement",
    ),
];

/// W0 matrix rows that W2 (`025` T143/T145/T152) now implements. They keep
/// their surface in the matrix, but the row asserts the accepted path —
/// direct and under `EXPLAIN` — instead of a refusal, so a regression that
/// restores the `48`/`UNKNOWN_FUNCTION` fails here too.
const IMPLEMENTED_ROWS: &[(&str, &str)] = &[
    ("select clause", "SELECT s FROM t GROUP BY s"),
    ("select clause", "SELECT DISTINCT s FROM t"),
    ("function", "SELECT count(id) FROM t"),
    (
        "type",
        "CREATE TABLE t (g String, s AggregateFunction(sum, UInt64)) ENGINE = AggregatingMergeTree() ORDER BY g",
    ),
    ("subquery", "SELECT s FROM (SELECT s FROM t) AS d"),
    ("engine", "CREATE TABLE t (a UInt64) ENGINE = Log"),
    // `025` T172 makes the date helpers real; the partition-helper surface is
    // still covered above by a name the registry does not implement.
    ("partition helper", "SELECT toYYYYMM(d) FROM t"),
    // `025` T173 recognizes `FORMAT` in both directions; the surface stays in
    // the matrix and asserts that it parses and binds.
    ("insert form", "INSERT INTO t FORMAT TSV"),
    ("format", "SELECT * FROM t FORMAT XML"),
];

fn assert_named(sql: &str, code: u32, needle: &str) -> spacestorage_chsql::ClickHouseError {
    support::ch::assert_refusal(sql, code, needle)
}

/// T003: every §8 surface has a row that names its code and identifier. The
/// gate rule is enforced by `wave0_` matching four named tests; this function is
/// one of them.
#[test]
fn wave0_refusal_matrix_names_every_surface() {
    let mut surfaces = std::collections::BTreeSet::new();
    for (surface, sql, code, needle) in PARSE_ROWS {
        assert_named(sql, *code, needle);
        surfaces.insert(*surface);
    }

    // W2 implements these former refusals; the surface stays in the matrix and
    // the accepted binding path is asserted.
    for (surface, sql) in IMPLEMENTED_ROWS {
        let parsed = parse(sql).unwrap_or_else(|error| panic!("{sql} must parse: {error}"));
        spacestorage_chsql::sema::bind_with(
            &parsed,
            &spacestorage_chsql::sema::SingleTable(&support::ch::descriptor()),
            "default",
            "default",
        )
        .unwrap_or_else(|error| panic!("{sql} must bind: {error}"));
        surfaces.insert(*surface);
    }

    // Semantic rows that need a descriptor: a Float64 key and a system table.
    let error = support::ch::bind("CREATE TABLE t (f Float64) ENGINE = MergeTree() ORDER BY f")
        .expect_err("Float64 key must refuse");
    assert_eq!(error.code, BAD_ARGUMENTS);
    assert!(error.message.contains('f'), "{error}");
    surfaces.insert("table key");

    let error = support::ch::bind("SELECT * FROM system.databases")
        .expect_err("an unbacked system table must refuse");
    assert!(
        error.code == spacestorage_chsql::refusal::UNKNOWN_TABLE
            || error.code == spacestorage_chsql::refusal::UNKNOWN_DATABASE,
        "{error}"
    );
    assert!(
        error.message.contains("system"),
        "system name must be named: {error}"
    );
    surfaces.insert("system");

    // Executor-level rows: the code/name table is the single vocabulary the
    // native and HTTP transports render, so pin the code and symbolic name.
    for (surface, code, name) in [
        ("read consistency", TIMEOUT_EXCEEDED, "TIMEOUT_EXCEEDED"),
        ("admission", TOO_MANY_SIMULTANEOUS_QUERIES, "TOO_MANY_SIMULTANEOUS_QUERIES"),
        ("quota", QUOTA_EXCEEDED, "QUOTA_EXCEEDED"),
        ("RBAC", ACCESS_DENIED, "ACCESS_DENIED"),
        ("memory", MEMORY_LIMIT_EXCEEDED, "MEMORY_LIMIT_EXCEEDED"),
        ("space", NOT_ENOUGH_SPACE, "NOT_ENOUGH_SPACE"),
    ] {
        assert_eq!(
            spacestorage_chsql::refusal::name_for(code),
            Some(name),
            "{surface}"
        );
        assert!(
            CODE_TABLE.contains(&(code, name)),
            "{surface}: {code} missing from CODE_TABLE"
        );
        surfaces.insert(surface);
    }

    // Every §8 surface is represented exactly once by name; a missing surface is
    // a matrix gap, not a green run.
    let expected = [
        "statement",
        "select clause",
        "subquery",
        "function",
        "partition helper",
        "table function",
        "output redirect",
        "operator",
        "type",
        "table key",
        "engine",
        "DDL clause",
        "DDL setting",
        "insert form",
        "format",
        "system",
        "multi-statement",
        "read consistency",
        "admission",
        "quota",
        "RBAC",
        "memory",
        "space",
    ];
    for surface in expected {
        assert!(surfaces.contains(surface), "surface {surface} is not covered");
    }
}

/// T004: `EXPLAIN` runs the same binding path, so a refused statement is refused
/// with the same code instead of printing a plan.
#[test]
fn wave0_explain_refuses_like_execution() {
    for (surface, sql, code, needle) in PARSE_ROWS {
        let direct = assert_named(sql, *code, needle);
        let explained = support::ch::refusal_of(&format!("EXPLAIN {sql}"));
        assert_eq!(explained.code, direct.code, "{surface}: {explained}");
        assert!(
            explained.message.contains(needle),
            "{surface}: EXPLAIN dropped {needle:?}: {explained}"
        );
    }

    // The same binding path now accepts what W2 implements, with and without
    // `EXPLAIN`: the plan is delegated to the inner statement.
    for (surface, sql) in IMPLEMENTED_ROWS {
        let direct = parse(sql).unwrap_or_else(|error| panic!("{surface}: {error}"));
        let explained = parse(&format!("EXPLAIN {sql}"))
            .unwrap_or_else(|error| panic!("{surface}: EXPLAIN {error}"));
        for parsed in [&direct, &explained] {
            spacestorage_chsql::sema::bind_with(
                parsed,
                &spacestorage_chsql::sema::SingleTable(&support::ch::descriptor()),
                "default",
                "default",
            )
            .unwrap_or_else(|error| panic!("{surface}: {error}"));
        }
    }
}
