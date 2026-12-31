//! T006: the W1 accept/refuse table (`contracts/chsql-ast.md` §3.1).

use spacestorage_chsql::parse;
use spacestorage_chsql::refusal::{BAD_ARGUMENTS, NOT_IMPLEMENTED, SYNTAX_ERROR};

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
        "SELECT 1",
        "SELECT 1 AS one",
        "SELECT a, b AS c FROM db.t WHERE a >= 1 AND b IN (1, 2, 3) ORDER BY a DESC NULLS LAST LIMIT 10 OFFSET 5 FORMAT TSV",
        "SELECT * FROM t WHERE a BETWEEN 1 AND 5",
        "SELECT * FROM t WHERE a NOT BETWEEN 1 AND 5",
        "SELECT * FROM t WHERE a NOT IN (1, 2)",
        "SELECT * FROM t SETTINGS spacestorage_read_consistency = 'quorum' FORMAT JSONEachRow",
        "EXPLAIN SELECT * FROM t",
        // W2 (`025`): aggregation, grouping and projection breadth.
        "SELECT DISTINCT a FROM t",
        "SELECT a FROM t GROUP BY a",
        "SELECT a, count(*) FROM t GROUP BY a HAVING count(*) > 1",
        "SELECT a FROM t PREWHERE a > 1",
        "SELECT count(a) FROM t",
        "SELECT a FROM t ORDER BY 1",
        "SELECT a, sum(b) AS s FROM t GROUP BY a ORDER BY s DESC LIMIT 3",
        "SELECT a FROM t GROUP BY a WITH ROLLUP",
        "SELECT a FROM t GROUP BY a WITH CUBE",
        "SELECT a FROM t GROUP BY a WITH TOTALS",
        "SELECT a FROM t ORDER BY a LIMIT 2 WITH TIES",
        // W2 (`025`): joins, set operations, CTEs and subqueries.
        "SELECT a FROM t JOIN u ON t.a = u.a",
        "SELECT a FROM t LEFT JOIN u ON t.a = u.a",
        "SELECT a FROM t UNION ALL SELECT a FROM u",
        "SELECT a FROM t UNION DISTINCT SELECT a FROM u",
        "WITH x AS (SELECT a FROM t) SELECT a FROM x",
        "SELECT a FROM (SELECT a FROM t) AS s",
        "SELECT a FROM t WHERE a IN (SELECT b FROM u)",
        "SELECT a FROM t WHERE EXISTS (SELECT 1 FROM u)",
        "SELECT (SELECT max(a) FROM u) FROM t",
        // W2 (`025` T157): the implemented log family parses without a key.
        "CREATE TABLE t (a UInt64) ENGINE = Log",
        "CREATE TABLE t (a UInt64) ENGINE = TinyLog()",
        "CREATE TABLE t (a UInt64) ENGINE = StripeLog",
        // W3 (`025` T169): the additive scalar and parameterised inventory.
        "CREATE TABLE t (a Bool) ENGINE = MergeTree() ORDER BY a",
        "CREATE TABLE t (a UInt128, b UInt256, c Int128, d Int256) ENGINE = MergeTree() ORDER BY a",
        "CREATE TABLE t (a Float32) ENGINE = MergeTree() ORDER BY a",
        "CREATE TABLE t (a UUID) ENGINE = MergeTree() ORDER BY a",
        "CREATE TABLE t (a IPv4, b IPv6) ENGINE = MergeTree() ORDER BY a",
        "CREATE TABLE t (a Date32) ENGINE = MergeTree() ORDER BY a",
        "CREATE TABLE t (a DateTime64(6, '+03:00')) ENGINE = MergeTree() ORDER BY a",
        "CREATE TABLE t (a Decimal(18, 4)) ENGINE = MergeTree() ORDER BY a",
        "CREATE TABLE t (a Enum8('x' = 1, 'y' = 2)) ENGINE = MergeTree() ORDER BY a",
        "CREATE TABLE t (a Point, b Ring, c Polygon, d MultiPolygon) ENGINE = MergeTree() ORDER BY a",
    ] {
        parse(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }

    // Engines outside the built set are named. `Replicated*` was on this row
    // until `025` W4 (`T183`) built the family, so `Kafka` keeps the row.
    refuse(
        "CREATE TABLE t (a UInt64) ENGINE = Kafka() ORDER BY a",
        NOT_IMPLEMENTED,
        "Kafka",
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
    // `025` T257: TRUNCATE TABLE is implemented and no longer refused.
    parse("TRUNCATE TABLE t").expect("TRUNCATE TABLE");
    parse("TRUNCATE TABLE IF EXISTS t").expect("TRUNCATE TABLE IF EXISTS");
    parse("TRUNCATE t").expect("TRUNCATE (TABLE optional)");
    // `025` T158a: RENAME TABLE and EXCHANGE TABLES are accepted.
    parse("RENAME TABLE a TO b").expect("RENAME TABLE");
    parse("RENAME TABLE a TO b, c TO d").expect("RENAME TABLE pairs");
    parse("EXCHANGE TABLES a AND b").expect("EXCHANGE TABLES");
    // `025` T173: `FORMAT` is recognized for both directions; only the input
    // formats this build decodes are accepted at execution.
    parse("INSERT INTO t FORMAT TSV").expect("INSERT ... FORMAT parses");
    parse("INSERT INTO t FORMAT XML").expect("INSERT ... FORMAT XML parses");
    // `025` T151: `[LEFT] ARRAY JOIN` parses and binds (execution is covered by
    // `ch_analytics_prewhere_array`).
    parse("SELECT a FROM t ARRAY JOIN h").expect("ARRAY JOIN");
    parse("SELECT a FROM t LEFT ARRAY JOIN h AS e").expect("LEFT ARRAY JOIN");
    // W2 (`025`): FINAL and SAMPLE are accepted on the scan.
    parse("SELECT a FROM t FINAL").expect("FINAL");
    parse("SELECT a FROM t SAMPLE 0.1").expect("SAMPLE fraction");
    refuse(
        "SELECT a FROM t SAMPLE 100",
        NOT_IMPLEMENTED,
        "row count is not implemented",
    );
    refuse(
        "WITH RECURSIVE x AS (SELECT 1 AS a) SELECT a FROM x",
        NOT_IMPLEMENTED,
        "recursive",
    );
    refuse("SELECT a FROM t INTERSECT SELECT a FROM u", NOT_IMPLEMENTED, "INTERSECT");
    // Non-aggregate functions are UNKNOWN_FUNCTION (`count` is W2, not W1).
    // W3 implements `CAST` with its dedicated type-argument grammar.
    parse("SELECT CAST(a AS UInt64) FROM t").expect("CAST is supported");
    // Operators and constructs.
    refuse("SELECT a FROM t WHERE a LIKE 'x'", NOT_IMPLEMENTED, "LIKE");
    refuse("SELECT a FROM t WHERE a IS NULL", NOT_IMPLEMENTED, "IS NULL");
    refuse("SELECT t.* FROM t", NOT_IMPLEMENTED, "qualifier");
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
    refuse("SELECT a FROM t LIMIT -1", SYNTAX_ERROR, "LIMIT");
    parse("SELECT a FROM t FORMAT XML").expect("FORMAT XML is implemented");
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
    // `025` T166: composites are part of the accepted type tree now.
    parse("CREATE TABLE t (a Array(UInt64)) ENGINE = MergeTree() ORDER BY a")
        .expect("Array column");
    // Empty input is a syntax error, never a panic.
    refuse("", SYNTAX_ERROR, "empty statement");
}
