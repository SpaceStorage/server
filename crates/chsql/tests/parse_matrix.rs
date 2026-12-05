//! T006: the W1 accept/refuse table (`contracts/chsql-ast.md` §3.1).

use spacestorage_chsql::parse;
use spacestorage_chsql::refusal::{
    BAD_ARGUMENTS, NOT_IMPLEMENTED, SYNTAX_ERROR, UNKNOWN_FUNCTION,
};

fn refuse(sql: &str, code: u32, needle: &str) {
    let error = parse(sql).expect_err(sql);
    assert_eq!(error.code, code, "{sql}: {error}");
    assert!(
        error.message.to_lowercase().contains(&needle.to_lowercase()),
        "{sql}: {:?} does not name {needle:?}",
        error.message
    );
    // The empty statement has no SQL to leak; every other refusal must not echo
    // its input, which keeps messages safe to surface on the wire.
    if !sql.is_empty() {
        assert!(!error.message.contains(sql), "{sql}: message leaks SQL");
    }
}

#[test]
fn w1_clause_matrix() {
    // Accepted forms.
    for sql in [
        "CREATE TABLE t (d Date, id UInt64, s String DEFAULT 'x') ENGINE = MergeTree() PARTITION BY toYYYYMM(d) ORDER BY (d, id) SETTINGS index_granularity = 8192",
        "CREATE TABLE IF NOT EXISTS db.t (d Date, id UInt64) ENGINE = MergeTree() PARTITION BY toYYYYMMDD(d) ORDER BY (d) PRIMARY KEY (d)",
        "CREATE TABLE t (d Date, s String) ENGINE = MergeTree() PARTITION BY d ORDER BY d",
        "DROP TABLE t",
        "DROP TABLE IF EXISTS db.t SYNC",
        "INSERT INTO t (d, id) VALUES ('2026-01-01', 1), ('2026-01-02', 2)",
        "INSERT INTO t VALUES ('2026-01-01', 1)",
        "INSERT INTO t SELECT * FROM t2",
        "SELECT * FROM t",
        "SELECT a, b AS c FROM db.t WHERE a >= 1 AND b IN (1, 2, 3) ORDER BY a DESC NULLS LAST LIMIT 10 OFFSET 5 FORMAT TSV",
        "SELECT * FROM t WHERE a BETWEEN 1 AND 5",
        "SELECT * FROM t WHERE a NOT BETWEEN 1 AND 5",
        "SELECT * FROM t WHERE a NOT IN (1, 2)",
        "SELECT * FROM t SETTINGS spacestorage_read_consistency = 'quorum' FORMAT JSONEachRow",
        "EXPLAIN SELECT * FROM t",
    ] {
        parse(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }

    // Engines other than MergeTree are named.
    refuse(
        "CREATE TABLE t (a UInt64) ENGINE = Log() ORDER BY a",
        NOT_IMPLEMENTED,
        "Log",
    );
    refuse(
        "CREATE TABLE t (a UInt64) ENGINE = ReplicatedMergeTree() ORDER BY a",
        NOT_IMPLEMENTED,
        "ReplicatedMergeTree",
    );
    // A non-column ORDER BY expression is named.
    refuse(
        "CREATE TABLE t (a UInt64) ENGINE = MergeTree() ORDER BY a + 1",
        NOT_IMPLEMENTED,
        "ORDER BY expression",
    );
    refuse(
        "CREATE TABLE t (a UInt64) ENGINE = MergeTree() PARTITION BY a + 1 ORDER BY a",
        NOT_IMPLEMENTED,
        "PARTITION BY expression",
    );
    // SETTINGS keys outside the allowlist are BAD_ARGUMENTS, not silent.
    refuse(
        "CREATE TABLE t (a UInt64) ENGINE = MergeTree() ORDER BY a SETTINGS storage_policy = 'x'",
        BAD_ARGUMENTS,
        "storage_policy",
    );
    // DEFAULT/ALIAS/MATERIALIZED.
    refuse(
        "CREATE TABLE t (a UInt64 DEFAULT 1 + 1) ENGINE = MergeTree() ORDER BY a",
        NOT_IMPLEMENTED,
        "DEFAULT expression",
    );
    refuse(
        "CREATE TABLE t (a UInt64 MATERIALIZED 1) ENGINE = MergeTree() ORDER BY a",
        NOT_IMPLEMENTED,
        "MATERIALIZED",
    );
    // Statement verbs and clauses outside W1.
    refuse("TRUNCATE TABLE t", NOT_IMPLEMENTED, "TRUNCATE");
    refuse("RENAME TABLE a TO b", NOT_IMPLEMENTED, "RENAME");
    refuse(
        "INSERT INTO t FORMAT TSV",
        NOT_IMPLEMENTED,
        "INSERT ... FORMAT",
    );
    refuse("SELECT DISTINCT a FROM t", NOT_IMPLEMENTED, "DISTINCT");
    refuse(
        "SELECT a FROM t GROUP BY a",
        NOT_IMPLEMENTED,
        "GROUP BY",
    );
    refuse("SELECT a FROM t HAVING a > 1", NOT_IMPLEMENTED, "HAVING");
    refuse("SELECT a FROM t JOIN u ON a = b", NOT_IMPLEMENTED, "JOIN");
    refuse("SELECT a FROM t PREWHERE a > 1", NOT_IMPLEMENTED, "PREWHERE");
    refuse("SELECT a FROM t FINAL", NOT_IMPLEMENTED, "FINAL");
    refuse("SELECT a FROM t UNION SELECT a FROM u", NOT_IMPLEMENTED, "UNION");
    refuse("WITH x AS (SELECT 1)", NOT_IMPLEMENTED, "WITH");
    // Functions are UNKNOWN_FUNCTION.
    refuse("SELECT count(a) FROM t", UNKNOWN_FUNCTION, "count");
    refuse("SELECT CAST(a AS UInt64) FROM t", UNKNOWN_FUNCTION, "CAST");
    // Operators and constructs.
    refuse("SELECT a FROM t WHERE a LIKE 'x'", NOT_IMPLEMENTED, "LIKE");
    refuse("SELECT a FROM t WHERE a IS NULL", NOT_IMPLEMENTED, "IS NULL");
    refuse("SELECT a FROM (SELECT a FROM t)", SYNTAX_ERROR, "FROM");
    refuse(
        "SELECT a FROM t WHERE a IN (SELECT b FROM u)",
        NOT_IMPLEMENTED,
        "subquery",
    );
    refuse("SELECT t.* FROM t", NOT_IMPLEMENTED, "qualified wildcard");
    refuse(
        "SELECT a FROM db.t.x",
        NOT_IMPLEMENTED,
        "more than two parts",
    );
    refuse(
        "SELECT a FROM t; SELECT a FROM t",
        NOT_IMPLEMENTED,
        "multi-statement batches",
    );
    refuse("SELECT a FROM t ORDER BY 1", NOT_IMPLEMENTED, "ordinal");
    refuse("SELECT a FROM t LIMIT -1", SYNTAX_ERROR, "LIMIT");
    refuse("SELECT a FROM t FORMAT XML", NOT_IMPLEMENTED, "XML");
    // Types.
    refuse(
        "CREATE TABLE t (a FixedString(0)) ENGINE = MergeTree() ORDER BY a",
        BAD_ARGUMENTS,
        "FixedString",
    );
    refuse(
        "CREATE TABLE t (a FixedString(65536)) ENGINE = MergeTree() ORDER BY a",
        BAD_ARGUMENTS,
        "FixedString",
    );
    refuse(
        "CREATE TABLE t (a FixedString('x')) ENGINE = MergeTree() ORDER BY a",
        SYNTAX_ERROR,
        "FixedString",
    );
    refuse(
        "CREATE TABLE t (a Bool) ENGINE = MergeTree() ORDER BY a",
        NOT_IMPLEMENTED,
        "Bool",
    );
    refuse(
        "CREATE TABLE t (a Nullable(UInt64)) ENGINE = MergeTree() ORDER BY a",
        NOT_IMPLEMENTED,
        "Nullable",
    );
    // Empty input is a syntax error, never a panic.
    refuse("", SYNTAX_ERROR, "empty statement");
}
