//! Shared `025` W0 helpers: a minimal descriptor for semantic refusals and the
//! `chsql` bind entry point.

use spacestorage_chsql::ClickHouseError;
use spacestorage_chsql::sema::{self, BoundStatement};
use spacestorage_query::columnar_ir::{ColumnDef, ColumnarTableInfo, PartitionSpec, TableSource};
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
        codec: None,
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
        partition_by: PartitionSpec::ToYYYYMM { column: "d".into() },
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

/// Parse and bind against [`descriptor`].
pub fn bind(sql: &str) -> Result<BoundStatement, ClickHouseError> {
    let parsed = spacestorage_chsql::parse(sql)?;
    let descriptor = descriptor();
    sema::bind(&parsed, &descriptor, "default", "default")
}

/// The refusal for a statement text, panicking if it unexpectedly binds: a
/// front-end refusal is either a parse error or a semantic (`sema`) error, and
/// the W0 matrix must keep refusing at whichever layer owns the surface now.
pub fn refusal_of(sql: &str) -> ClickHouseError {
    let parsed = match spacestorage_chsql::parse(sql) {
        Ok(parsed) => parsed,
        Err(error) => return error,
    };
    match sema::bind(&parsed, &descriptor(), "default", "default") {
        Ok(_) => panic!("{sql} parsed and bound but must refuse"),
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

/// Every table a multi-source statement may name, resolved by `(database, table)`.
pub struct MapResolver {
    tables: std::collections::BTreeMap<(String, String), ColumnarTableInfo>,
    /// Live identities. Empty means the documented demo path (no identity
    /// store), where a declared definer is trusted.
    principals: std::collections::BTreeSet<String>,
    /// `(principal, database, table)` read/write grants.
    grants: std::collections::BTreeSet<(String, String, String)>,
    principal: Option<String>,
}

impl MapResolver {
    pub fn new(tables: &[ColumnarTableInfo]) -> Self {
        let tables = tables
            .iter()
            .map(|table| ((table.database.clone(), table.name.clone()), table.clone()))
            .collect();
        Self {
            tables,
            principals: Default::default(),
            grants: Default::default(),
            principal: None,
        }
    }

    /// Wire a caller principal. With at least one identity or grant the
    /// resolver stops behaving like the demo path.
    pub fn with_principal(mut self, principal: &str) -> Self {
        self.principal = Some(principal.to_string());
        self
    }

    /// Register a live identity (a defner must exist at query time).
    pub fn with_identity(mut self, principal: &str) -> Self {
        self.principals.insert(principal.to_string());
        self
    }

    /// Grant `principal` read/write on `database.table`.
    pub fn grant(mut self, principal: &str, database: &str, table: &str) -> Self {
        self.grants.insert((
            principal.to_string(),
            database.to_string(),
            table.to_string(),
        ));
        self
    }

    fn auth_configured(&self) -> bool {
        !self.principals.is_empty() || !self.grants.is_empty()
    }
}

impl spacestorage_chsql::sema::TableResolver for MapResolver {
    fn resolve(&self, database: &str, table: &str) -> Result<ColumnarTableInfo, ClickHouseError> {
        self.tables
            .get(&(database.to_string(), table.to_string()))
            .cloned()
            .ok_or_else(|| ClickHouseError::unknown_table(table, None))
    }

    fn list_tables(&self) -> Result<Vec<ColumnarTableInfo>, ClickHouseError> {
        Ok(self.tables.values().cloned().collect())
    }

    fn resolve_dictionary(
        &self,
        database: &str,
        table: &str,
    ) -> Result<ColumnarTableInfo, ClickHouseError> {
        let descriptor = self.resolve(database, table)?;
        if !spacestorage_query::columnar_ir::is_dictionary_engine(&descriptor.engine) {
            return Err(ClickHouseError::not_implemented(
                format!(
                    "{}.{} is a {}, not a dictionary",
                    descriptor.database, descriptor.name, descriptor.engine
                ),
                spacestorage_chsql::span::Span::new(0, 0),
            ));
        }
        Ok(descriptor)
    }

    fn principal(&self) -> Option<&str> {
        self.principal.as_deref()
    }

    fn principal_exists(&self, principal: &str) -> bool {
        if !self.auth_configured() {
            return true;
        }
        self.principals.contains(principal)
    }

    fn authorize_read_as(
        &self,
        principal: Option<&str>,
        database: &str,
        table: &str,
        _write: bool,
    ) -> Result<(), ClickHouseError> {
        if !self.auth_configured() {
            return Ok(());
        }
        let Some(principal) = principal else {
            return Err(ClickHouseError::new(
                spacestorage_chsql::refusal::ACCESS_DENIED,
                format!("no authenticated principal for {database}.{table}"),
            ));
        };
        if self.grants.contains(&(
            principal.to_string(),
            database.to_string(),
            table.to_string(),
        )) {
            Ok(())
        } else {
            Err(ClickHouseError::new(
                spacestorage_chsql::refusal::ACCESS_DENIED,
                format!("principal {principal} has no grant on {database}.{table}"),
            ))
        }
    }
}

/// Parse → bind (multi-table resolver) → lower. The gate for `T147`/`T148`/
/// `T150` uses this so a join/subquery/set-op statement resolves every table it
/// names, exactly as the handler does through `ColumnarOps::table_info`.
pub fn plan_for_tables(
    sql: &str,
    tables: &[ColumnarTableInfo],
    namespace: &str,
    database: &str,
) -> Result<RelationalPlan, ClickHouseError> {
    let resolver = MapResolver::new(tables);
    plan_with_resolver(sql, &resolver, namespace, database)
}

/// Bind and lower against an already-configured resolver (grants/principal).
pub fn plan_with_resolver(
    sql: &str,
    resolver: &MapResolver,
    namespace: &str,
    database: &str,
) -> Result<RelationalPlan, ClickHouseError> {
    let parsed = spacestorage_chsql::parse(sql)?;
    let bound = spacestorage_chsql::sema::bind_with(&parsed, resolver, namespace, database)?;
    Ok(spacestorage_chsql::lower::lower(bound))
}

/// Every descriptor the engine currently holds for `namespace`.
pub fn catalog_tables(engine: &ColumnarEngine, namespace: &str) -> Vec<ColumnarTableInfo> {
    engine.catalog().list(namespace)
}

pub async fn open_engine() -> (std::sync::Arc<ColumnarEngine>, tempfile::TempDir) {
    open_engine_with(ColumnarEngineConfig::default()).await
}

pub async fn open_engine_with(
    config: ColumnarEngineConfig,
) -> (std::sync::Arc<ColumnarEngine>, tempfile::TempDir) {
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

/// Run a plan with a real statement text and principal, as the ClickHouse
/// handler does. `system.query_log`/`system.processes` see this text (`T158`).
pub async fn run_with_query(
    engine: &ColumnarEngine,
    plan: RelationalPlan,
    query: &str,
    principal: &str,
) -> Result<ColumnarResult, ExecError> {
    run_with_query_cancel(engine, plan, query, principal, CancelToken::new()).await
}

/// The cancellation-carrying form of [`run_with_query`].
pub async fn run_with_query_cancel(
    engine: &ColumnarEngine,
    plan: RelationalPlan,
    query: &str,
    principal: &str,
    cancel: CancelToken,
) -> Result<ColumnarResult, ExecError> {
    use spacestorage_query::capability::{ColumnarExec, ColumnarOps};
    let mut options = spacestorage_query::QueryOptions::default();
    options.principal = Some(principal.into());
    options.query_text = Some(query.into());
    let ctx = ColumnarExec {
        namespace: "default",
        session: "test",
        protocol: "clickhouse",
        plan: &plan,
        prune: None,
        options: &options,
        cancel: &cancel,
        protocol_format: None,
    };
    engine.execute(ctx).await
}

/// Decode a result into `(name, domain, values)` in projection order.
pub fn result_columns(result: &ColumnarResult) -> Vec<(String, ValueDomain, Vec<LiteralValue>)> {
    let mut out: Vec<(String, ValueDomain, Vec<LiteralValue>)> = Vec::new();
    for batch in &result.batches {
        for (position, column) in batch.columns.iter().enumerate() {
            let meta = &result.schema[position];
            let values =
                spacestorage_columnar::format::decode_batch_column(column, batch.rows as usize)
                    .unwrap();
            match out.get_mut(position) {
                Some((_, _, existing)) => existing.extend(values),
                None => out.push((meta.name.clone(), meta.domain.clone(), values)),
            }
        }
    }
    // A zero-row result still has a schema: return one entry per column.
    if out.is_empty() {
        for meta in &result.schema {
            out.push((meta.name.clone(), meta.domain.clone(), Vec::new()));
        }
    }
    out
}

/// One honest row view of a result, useful for order assertions.
pub fn result_rows(result: &ColumnarResult) -> Vec<Vec<LiteralValue>> {
    let columns = result_columns(result);
    let rows = columns
        .first()
        .map(|(_, _, values)| values.len())
        .unwrap_or(0);
    (0..rows)
        .map(|row| {
            columns
                .iter()
                .map(|(_, _, values)| values[row].clone())
                .collect()
        })
        .collect()
}
