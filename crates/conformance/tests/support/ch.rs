//! Shared `025` W0 helpers: a minimal descriptor for semantic refusals and the
//! `chsql` bind entry point.

use spacestorage_chsql::sema::{self, BoundStatement};
use spacestorage_chsql::ClickHouseError;
use spacestorage_query::columnar_ir::{
    ColumnDef, ColumnarTableInfo, PartitionSpec, TableSource,
};
use spacestorage_types::ValueDomain;
use uuid::Uuid;

fn column(name: &str, ordinal: u16, domain: ValueDomain) -> ColumnDef {
    ColumnDef {
        name: name.into(),
        ordinal,
        domain,
        nullable: false,
        default: None,
        comment: None,
    }
}

/// The descriptor every semantic refusal is checked against: the 13 W1 domains,
/// ordered by `d,id`, partitioned by month.
pub fn descriptor() -> ColumnarTableInfo {
    ColumnarTableInfo {
        table_id: Uuid::nil(),
        namespace: "default".into(),
        database: "default".into(),
        name: "t".into(),
        engine: "MergeTree".into(),
        columns: vec![
            column("d", 0, ValueDomain::Date),
            column("id", 1, ValueDomain::Uint64),
            column("s", 2, ValueDomain::Utf8),
            column("i8", 3, ValueDomain::Int8),
            column("i16", 4, ValueDomain::Int16),
            column("i32", 5, ValueDomain::Int32),
            column("i64", 6, ValueDomain::Int64),
            column("u8", 7, ValueDomain::Uint8),
            column("u16", 8, ValueDomain::Uint16),
            column("u32", 9, ValueDomain::Uint32),
            column("u64", 10, ValueDomain::Uint64),
            column("f", 11, ValueDomain::Float64),
            column("fixed", 12, ValueDomain::FixedString { len: 4 }),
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
        source: TableSource::User {
            database: "default".into(),
            table: "t".into(),
        },
    }
}

/// Parse and bind against [`descriptor`].
pub fn bind(sql: &str) -> Result<BoundStatement, ClickHouseError> {
    let parsed = spacestorage_chsql::parse(sql)?;
    let descriptor = descriptor();
    sema::bind(&parsed, &descriptor, "default", "default")
}

/// The refusal for a statement text, panicking if it unexpectedly parses.
pub fn refusal_of(sql: &str) -> ClickHouseError {
    match spacestorage_chsql::parse(sql) {
        Ok(_) => panic!("{sql} parsed but must refuse"),
        Err(error) => error,
    }
}

/// Assert the code, the symbolic name and the identifier the message must name.
/// The message must not echo the whole statement or carry a secret (the
/// `contracts/wire-refusals.md` §2 rule every transport relies on).
pub fn assert_refusal(sql: &str, code: u32, needle: &str) -> ClickHouseError {
    let error = refusal_of(sql);
    assert_eq!(error.code, code, "{sql}: {error}");
    assert_eq!(
        Some(error.name),
        spacestorage_chsql::refusal::name_for(code),
        "{sql}: code/name mismatch"
    );
    let message = error.message.to_ascii_lowercase();
    assert!(
        message.contains(&needle.to_ascii_lowercase()),
        "{sql}: {:?} does not name {needle:?}",
        error.message
    );
    assert!(
        sql.len() < 8 || !message.contains(&sql.to_ascii_lowercase()),
        "{sql}: message echoes the whole statement"
    );
    for secret in ["password", "passwd", "secret", "token"] {
        assert!(!message.contains(secret), "{sql}: message leaks {secret:?}");
    }
    error
}

/// The golden `Exception` packet from `contracts/wire-refusals.md` §3.4, used by
/// hand-encoded wire tests. The nested-exception flag is always `0` in W1.
#[allow(dead_code)] // W1 hand-encoded wire tests use the golden encoder.
pub fn native_exception_frame(code: u32, name: &str, message: &str) -> Vec<u8> {
    fn varint(out: &mut Vec<u8>, mut value: u64) {
        loop {
            let byte = (value & 0x7f) as u8;
            value >>= 7;
            if value == 0 {
                out.push(byte);
                return;
            }
            out.push(byte | 0x80);
        }
    }
    fn string(out: &mut Vec<u8>, value: &str) {
        varint(out, value.len() as u64);
        out.extend_from_slice(value.as_bytes());
    }

    let mut out = Vec::new();
    out.push(2); // Exception packet id
    out.extend_from_slice(&(code as i32).to_le_bytes());
    string(&mut out, name);
    string(&mut out, message);
    string(&mut out, ""); // stack_trace
    out.push(0); // has_nested
    out
}

// -- engine harness (025 Phase 15–17) --------------------------------------

use spacestorage_columnar::engine::{ColumnarEngine, ColumnarEngineConfig};
use spacestorage_query::capability::ColumnarResult;
use spacestorage_query::relational::{LiteralValue, RelationalPlan};
use spacestorage_query::{CancelToken, ExecError};

/// A DDL-only descriptor stub: `sema::bind` checks the target name, and the
/// `CREATE` statement itself supplies every column.
pub fn stub(name: &str) -> ColumnarTableInfo {
    let mut descriptor = descriptor();
    descriptor.name = name.into();
    descriptor.source = TableSource::User {
        database: "default".into(),
        table: name.into(),
    };
    descriptor
}

/// Parse → bind → lower, exactly the front end the handler uses.
pub fn plan_for(
    sql: &str,
    descriptor: &ColumnarTableInfo,
    namespace: &str,
    database: &str,
) -> Result<RelationalPlan, ClickHouseError> {
    let parsed = spacestorage_chsql::parse(sql)?;
    let bound = spacestorage_chsql::sema::bind(&parsed, descriptor, namespace, database)?;
    Ok(spacestorage_chsql::lower::lower(bound))
}

pub async fn open_engine() -> (
    std::sync::Arc<ColumnarEngine>,
    tempfile::TempDir,
) {
    open_engine_with(ColumnarEngineConfig::default()).await
}

pub async fn open_engine_with(
    config: ColumnarEngineConfig,
) -> (
    std::sync::Arc<ColumnarEngine>,
    tempfile::TempDir,
) {
    let dir = tempfile::tempdir().unwrap();
    let engine = ColumnarEngine::open(dir.path().to_path_buf(), config)
        .await
        .unwrap();
    (engine, dir)
}

/// Run one already-built plan in the `default` namespace.
pub async fn run(
    engine: &ColumnarEngine,
    plan: RelationalPlan,
) -> Result<ColumnarResult, ExecError> {
    engine
        .execute_relational("default", plan, CancelToken::new())
        .await
}

/// Decode a result into `(name, domain, values)` in projection order.
pub fn result_columns(
    result: &ColumnarResult,
) -> Vec<(String, ValueDomain, Vec<LiteralValue>)> {
    let mut out: Vec<(String, ValueDomain, Vec<LiteralValue>)> = Vec::new();
    for batch in &result.batches {
        for (position, column) in batch.columns.iter().enumerate() {
            let meta = &result.schema[position];
            let values = spacestorage_columnar::format::decode_batch_column(
                column,
                batch.rows as usize,
            )
            .unwrap();
            match out.get_mut(position) {
                Some((_, _, existing)) => existing.extend(values),
                None => out.push((meta.name.clone(), meta.domain, values)),
            }
        }
    }
    // A zero-row result still has a schema: return one entry per column.
    if out.is_empty() {
        for meta in &result.schema {
            out.push((meta.name.clone(), meta.domain, Vec::new()));
        }
    }
    out
}

/// One honest row view of a result, useful for order assertions.
pub fn result_rows(result: &ColumnarResult) -> Vec<Vec<LiteralValue>> {
    let columns = result_columns(result);
    let rows = columns.first().map(|(_, _, values)| values.len()).unwrap_or(0);
    (0..rows)
        .map(|row| columns.iter().map(|(_, _, values)| values[row].clone()).collect())
        .collect()
}
