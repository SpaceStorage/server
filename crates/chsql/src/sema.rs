//! Name resolution and type checking (`contracts/chsql-ast.md` §5).
//!
//! `bind` never reads storage: the caller resolves the table through
//! `ColumnarCatalog` and passes its `ColumnarTableInfo`. The output is pure data
//! that `lower` turns into the one relational IR.

use std::collections::{BTreeMap, BTreeSet};

use spacestorage_types::ValueDomain;

use crate::ast::*;
use crate::refusal::{
    BAD_ARGUMENTS, ClickHouseError, NOT_IMPLEMENTED, TABLE_ALREADY_EXISTS, TYPE_MISMATCH,
    UNKNOWN_FUNCTION,
};
use spacestorage_query::columnar_ir;
use spacestorage_query::columnar_ir::{
    ColumnDef, ColumnarTableInfo, PartitionSpec, TableSource,
};
use spacestorage_query::relational::{CatalogStatement, CastMode, LiteralValue};

#[derive(Debug, Clone, PartialEq)]
pub struct BoundStatement {
    pub kind: BoundKind,
    pub table: ColumnarTableInfo,
    pub referenced_columns: Vec<u16>,
    pub format: Option<Format>,
    pub namespace: String,
    pub database: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BoundKind {    CreateTable {
        info: ColumnarTableInfo,
        if_not_exists: bool,
    },
    DropTable { database: String, table: String, if_exists: bool },
    /// `TRUNCATE TABLE …` (`FR-CH-016`).
    TruncateTable { database: String, table: String, if_exists: bool },
    Insert {
        columns: Vec<u16>,
        values: Option<Vec<Vec<BoundExpr>>>,
        select: Option<Box<BoundSelect>>,
    },
    Select(BoundSelect),
    /// `ALTER TABLE … UPDATE|DELETE|MATERIALIZE TTL` (`FR-CH-080/081/082`).
    Alter {
        table: ColumnarTableInfo,
        commands: Vec<BoundAlterCommand>,
    },
    /// `RENAME TABLE a TO b [, …]` (`FR-CH-016/249`).
    RenameTable { pairs: Vec<BoundRename> },
    /// `EXCHANGE TABLES a AND b` (`FR-CH-016/249`).
    ExchangeTables {
        first: ColumnarTableInfo,
        second: ColumnarTableInfo,
    },
    Explain {
        kind: ExplainKind,
        inner: Box<BoundStatement>,
        /// `EXPLAIN AST` text rendered from the parsed statement tree.
        ast: String,
        /// `EXPLAIN SYNTAX` text: the statement re-rendered as SQL.
        syntax: String,
    },
    /// A catalog statement whose rows were computed here from live resolver
    /// state (`FR-CH-017`). The executor encodes exactly these rows.
    Catalog { output: CatalogOutput },
    /// `SET name = value`: session-scoped settings, applied by the caller.
    Set { settings: BTreeMap<String, String> },
    /// `CREATE [OR REPLACE] VIEW … AS SELECT …` (`025` W5 `FR-CH-155`).
    CreateView {
        info: ColumnarTableInfo,
        if_not_exists: bool,
        or_replace: bool,
    },
    /// `CREATE MATERIALIZED VIEW … TO target AS SELECT …` (`025` W5
    /// `FR-CH-156/158`).
    CreateMaterializedView {
        info: ColumnarTableInfo,
        source: String,
        target: String,
        select: Box<BoundSelect>,
        if_not_exists: bool,
        or_replace: bool,
    },
    /// `CREATE DICTIONARY …` (`025` W5 `FR-CH-159`). Every field was validated
    /// against the declared source table; the executor loads the snapshot.
    CreateDictionary {
        info: ColumnarTableInfo,
        if_not_exists: bool,
    },
    /// `SYSTEM RELOAD DICTIONARY db.name` (`025` W5 `FR-CH-159/163`).
    ReloadDictionary { database: String, table: String },
    /// `CREATE INDEX … ON t (column) TYPE … GRANULARITY n` (`025` W5
    /// `FR-CH-083`). The column ordinal was resolved against the live table; the
    /// executor parses the type and refuses one the read path does not consult.
    CreateIndex {
        table: ColumnarTableInfo,
        name: String,
        column: u16,
        index_type: String,
        granularity: u32,
        if_not_exists: bool,
    },
}

/// A pre-materialised catalog result plus the statement that produced it.
#[derive(Debug, Clone, PartialEq)]
pub struct CatalogOutput {    pub statement: CatalogStatement,
    pub columns: Vec<(String, ValueDomain)>,
    pub rows: Vec<Vec<LiteralValue>>,
}

/// One type-checked `ALTER TABLE` command (`FR-CH-080/081`).
#[derive(Debug, Clone, PartialEq)]
pub enum BoundAlterCommand {
    Update {
        /// `(target ordinal, new value expression)`.
        assignments: Vec<(u16, BoundExpr)>,
        /// The `PARTITION BY` value selected by `IN PARTITION`.
        partition: Option<String>,
        predicate: Option<BoundExpr>,
    },
    Delete {
        partition: Option<String>,
        predicate: BoundExpr,
    },
    MaterializeTtl,
    /// `MOVE PARTITION … TO TABLE …` (`FR-CH-016/249`).
    MovePartition {
        partition: BoundPartitionRef,
        destination: BoundPartitionDestination,
    },
    /// `DETACH PARTITION` (`FR-CH-085`).
    DetachPartition { partition: BoundPartitionRef },
    /// `DROP PARTITION` (`FR-CH-085`).
    DropPartition { partition: BoundPartitionRef },
    /// `ATTACH PARTITION` (`FR-CH-085`).
    AttachPartition { partition: BoundPartitionRef },
    /// `REPLACE PARTITION … FROM …` (`FR-CH-085`).
    ReplacePartition {
        partition: BoundPartitionRef,
        source: ColumnarTableInfo,
    },
    /// `FETCH PARTITION … FROM …` (`FR-CH-085`).
    FetchPartition {
        partition: BoundPartitionRef,
        source: ColumnarTableInfo,
    },
    /// `MODIFY COLUMN <name> <type>` (`FR-CH-062`): `column` is the ordinal, and
    /// `from`/`to` are the old and new declared domains the executor converts.
    ModifyColumn {
        column: u16,
        from: ValueDomain,
        to: ValueDomain,
        /// The normalized declared codec before/after; equal values mean a
        /// type-only change (`T174`).
        codec_from: Option<String>,
        codec_to: Option<String>,
    },
    /// `ADD|DROP|MATERIALIZE|CLEAR PROJECTION <name>` (`025` W5 `T200`,
    /// `FR-CH-084`). Only `Add` carries a definition; every other action names a
    /// declaration that already exists on the table.
    Projection {
        action: crate::ast::ProjectionAction,
        name: String,
        def: Option<columnar_ir::ProjectionDef>,
    },
}

/// One partition addressed by `ALTER TABLE … PARTITION`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundPartitionRef {
    pub text: String,
    pub by_id: bool,
}

/// Where `MOVE PARTITION` sends the parts.
#[derive(Debug, Clone, PartialEq)]
pub enum BoundPartitionDestination {
    Table(ColumnarTableInfo),
}

/// One arm of a bound `RENAME TABLE`.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundRename {
    pub from: ColumnarTableInfo,
    pub to_database: String,
    pub to_table: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BoundSelect {
    pub projection: Vec<BoundOutput>,
    /// `SELECT *`: the scan reads every column, represented by an empty
    /// projection (which means "all ordinals" in the IR).
    pub wildcard: bool,
    pub distinct: bool,
    pub prewhere: Option<BoundExpr>,
    pub filter: Option<BoundExpr>,
    pub group_by: Vec<BoundExpr>,
    pub group_sets: GroupSet,
    pub with_totals: bool,
    pub aggregates: Vec<BoundAggregate>,
    pub having: Option<BoundExpr>,
    pub order: Vec<BoundOrder>,
    pub limit: Option<u64>,
    pub offset: u64,
    pub with_ties: bool,
    pub settings: BTreeMap<String, String>,
    /// One entry per window-function occurrence (`T149`), in first-use order.
    pub windows: Vec<BoundWindow>,
    /// `FROM t FINAL` (`FR-CH-119`).
    pub final_state: bool,
    /// `FROM t SAMPLE fraction` (`FR-CH-118`), a value in `(0, 1]`.
    pub sample: Option<f64>,
    /// Multi-source plan (`T147`/`T148`/`T150`). `None` keeps the W1
    /// single-descriptor path and its exact lowering.
    pub source: Option<BoundSource>,
    pub joins: Vec<BoundJoin>,
    pub semi_joins: Vec<BoundJoin>,
    /// `[LEFT] ARRAY JOIN …` (`T151`).
    pub array_join: Option<BoundArrayJoin>,
    pub set_ops: Vec<BoundSetOp>,
    /// Output schema of this select, used when it becomes a derived table/CTE.
    pub output_schema: Vec<spacestorage_query::capability::ColumnMeta>,
    /// The statement's primary descriptor. A derived table/CTE needs it to
    /// lower its inner `Scan` even when the inner SELECT used the W1 binder.
    pub table: ColumnarTableInfo,
}

/// A resolved `FROM` source: a table, or the output of a derived table/CTE.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundSource {
    pub descriptor: ColumnarTableInfo,
    pub alias: Option<String>,
    pub width: u16,
    /// `Some` means the source is a subquery and lowering runs it as a node.
    pub query: Option<Box<BoundSelect>>,
    /// `Some` means the source is a safe table function (`T172`).
    pub function: Option<BoundTableFunction>,
}

/// A resolved safe table function (`FR-CH-180`). The schema and constants are
/// fixed here; the executor generates the rows under the documented limit.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundTableFunction {
    /// Canonical registry spelling.
    pub function: String,
    pub columns: Vec<(String, ValueDomain)>,
    /// `numbers`: `[start, count, step]`; `generateRandom`: `[count]`.
    pub args: Vec<LiteralValue>,
    /// `values`: already-typed rows.
    pub rows: Vec<Vec<LiteralValue>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BoundJoin {
    pub kind: spacestorage_query::request::JoinKind,
    pub right: BoundSource,
    /// `(left output position, right output position)` equality keys.
    pub on: Vec<(u16, u16)>,
    /// Residual predicate over the joined output positions.
    pub residual: Option<BoundExpr>,
    pub global: bool,
    pub asof: Option<(u16, u16)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BoundSetOp {
    pub kind: crate::ast::SetOpKind,
    pub select: Box<BoundSelect>,
}

/// A bound `[LEFT] ARRAY JOIN` (`T151`). Each item's `expr` is evaluated over
/// the input row, the joined source column is replaced in place (`target`) and
/// the optional alias is appended at `alias_ordinal`.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundArrayJoin {
    pub left: bool,
    pub items: Vec<BoundArrayJoinItem>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BoundArrayJoinItem {
    pub expr: BoundExpr,
    /// The element domain of the joined `Array(T)`.
    pub element_domain: ValueDomain,
    /// The scope ordinal whose array value the element replaces.
    pub target: Option<u16>,
    /// Appended alias column, in output position order.
    pub alias_ordinal: Option<u16>,
    pub alias: Option<String>,
}

/// Resolve one table descriptor by its database and table name. The handler
/// implements this over `ColumnarOps::table_info`; tests may use a map.
pub trait TableResolver {
    fn resolve(&self, database: &str, table: &str) -> Result<ColumnarTableInfo, ClickHouseError>;

    /// Every table visible to this resolver, for `SHOW TABLES`. A resolver that
    /// cannot enumerate refuses by name rather than returning an empty success.
    fn list_tables(&self) -> Result<Vec<ColumnarTableInfo>, ClickHouseError> {
        Err(ClickHouseError::not_implemented(
            "SHOW TABLES",
            Span::new(0, 0),
        ))
    }

    /// The visible databases. Derived from the live table list plus `system`, so
    /// an empty database is never invented.
    fn list_databases(&self) -> Result<Vec<String>, ClickHouseError> {
        let mut databases: BTreeSet<String> = self
            .list_tables()?
            .into_iter()
            .map(|table| table.database)
            .collect();
        databases.insert("system".into());
        Ok(databases.into_iter().collect())
    }

    /// `025` W4 (`FR-CH-101`): resolve a `Distributed` cluster name through the
    /// live control-plane topology. The default refuses `36 BAD_ARGUMENTS` by
    /// name, so a binder that was not given a topology source never accepts an
    /// unknown cluster and never falls back to a hardcoded shard list.
    fn resolve_cluster(&self, cluster: &str) -> Result<(), ClickHouseError> {
        Err(ClickHouseError::bad_arguments(
            format!("unknown cluster {cluster}"),
            Span::new(0, 0),
        ))
    }

    /// `025` W4 `FR-CH-104/154`: validate a `ReplicatedMergeTree(path, replica)`
    /// declaration against the live control-plane replication groups and
    /// membership. A resolver that is not wired to a control plane refuses by
    /// name instead of accepting a path as a filesystem location.
    fn replication_target(
        &self,
        path: &str,
        replica: &str,
        database: &str,
        table: &str,
    ) -> Result<spacestorage_query::distributed::ReplicationTarget, ClickHouseError> {
        let _ = (path, replica, database, table);
        Err(ClickHouseError::bad_arguments(
            "replication is not available on this node".to_string(),
            Span::new(0, 0),
        ))
    }

    /// The principal this resolver speaks for. `None` means no identity store
    /// is wired (the documented demo path), which allows every read.
    fn principal(&self) -> Option<&str> {
        None
    }

    /// Whether `principal` is a live identity. The demo path has no identity
    /// store, so a definer is trusted; a resolver with real auth overrides it.
    fn principal_exists(&self, principal: &str) -> bool {
        let _ = principal;
        true
    }

    /// Authorize one read/write as `principal` (`None` = demo path). A view's
    /// definer body runs under the definer principal here, never under the
    /// caller's grants.
    fn authorize_read_as(
        &self,
        principal: Option<&str>,
        database: &str,
        table: &str,
        write: bool,
    ) -> Result<(), ClickHouseError> {
        let _ = (principal, database, table, write);
        Ok(())
    }

    /// Resolve a dictionary catalog object by name (`FR-CH-159/162`).
    ///
    /// The default refuses `48` by name: a binder without a dictionary catalog
    /// must not accept `dictGet` and then behave as if the dictionary existed.
    /// The product resolver returns the live descriptor, whose
    /// `dictionary_definition()` is the durable definition `CREATE` stored.
    fn resolve_dictionary(
        &self,
        database: &str,
        table: &str,
    ) -> Result<ColumnarTableInfo, ClickHouseError> {
        Err(ClickHouseError::not_implemented(
            format!("dictionary {database}.{table} is not available on this resolver"),
            Span::new(0, 0),
        ))
    }

    /// Validate a view's declared security model for the caller and return its
    /// stored query text (`FR-CH-155`). The default enforces the namespace
    /// boundary plus the declared definer/invoker rule through the hooks above;
    /// a resolver with a real identity store inherits it.
    fn view_query(
        &self,
        view: &ColumnarTableInfo,
        caller_namespace: &str,
    ) -> Result<String, ClickHouseError> {
        if view.namespace != caller_namespace {
            return Err(ClickHouseError::new(
                crate::refusal::ACCESS_DENIED,
                format!(
                    "access to view {}.{} is denied outside namespace {}",
                    view.database, view.name, caller_namespace
                ),
            ));
        }
        match view
            .view_security()
            .unwrap_or(spacestorage_query::columnar_ir::ViewSecurity::Invoker)
        {
            spacestorage_query::columnar_ir::ViewSecurity::Invoker => self.authorize_read_as(
                self.principal(),
                &view.database,
                &view.name,
                false,
            )?,
            spacestorage_query::columnar_ir::ViewSecurity::Definer(definer) => {
                // The caller must still see the view itself.
                self.authorize_read_as(
                    self.principal(),
                    &view.database,
                    &view.name,
                    false,
                )?;
                if !self.principal_exists(&definer) {
                    return Err(ClickHouseError::new(
                        crate::refusal::ACCESS_DENIED,
                        format!(
                            "definer {definer} of view {}.{} does not exist",
                            view.database, view.name
                        ),
                    ));
                }
                // The definer must still hold the grant at query time.
                self.authorize_read_as(Some(&definer), &view.database, &view.name, false)?;
            }
        }
        view.view_query()
            .map(str::to_string)
            .ok_or_else(|| {
                ClickHouseError::new(
                    crate::refusal::NOT_IMPLEMENTED,
                    format!(
                        "view {}.{} has no stored query",
                        view.database, view.name
                    ),
                )
            })
    }
}

/// A resolver that knows exactly the W1 primary descriptor.
pub struct SingleTable<'a>(pub &'a ColumnarTableInfo);

impl TableResolver for SingleTable<'_> {
    fn resolve(&self, database: &str, table: &str) -> Result<ColumnarTableInfo, ClickHouseError> {
        if table == self.0.name && database == self.0.database {
            Ok(self.0.clone())
        } else {
            Err(ClickHouseError::unknown_table(table, None))
        }
    }

    fn list_tables(&self) -> Result<Vec<ColumnarTableInfo>, ClickHouseError> {
        Ok(vec![self.0.clone()])
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct BoundOutput {
    pub expr: BoundExpr,
    pub alias: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BoundAggregate {
    pub function: String,
    pub args: Vec<BoundExpr>,
    pub distinct: bool,
    pub alias: Option<String>,
    /// Optional aggregate parameter list, currently only the `groupArray(N)`
    /// cap (`T143`).
    pub limit: Option<u64>,
}

/// One `ORDER BY` key (`FR-CH-010`).
#[derive(Debug, Clone, PartialEq)]
pub enum BoundOrder {
    /// A plain select: an arbitrary expression over the source columns. Hidden
    /// keys are sorted below the projection and never leak into the output.
    Source { expr: BoundExpr, descending: bool },
    /// An aggregate or window select: a position in that node's output, plus
    /// the bound expression it resolved from (kept for `EXPLAIN`).
    Output {
        position: u16,
        expr: BoundExpr,
        descending: bool,
    },
}

/// One window-function occurrence (`T149`).
#[derive(Debug, Clone, PartialEq)]
pub struct BoundWindow {
    pub function: String,
    pub args: Vec<BoundExpr>,
    pub partition_by: Vec<BoundExpr>,
    pub order_by: Vec<(BoundExpr, bool)>,
    pub frame: BoundFrame,
    /// Result domain, resolved from the function and its first argument.
    pub domain: ValueDomain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoundFrame {
    pub kind: FrameKind,
    pub start: FrameBound,
    pub end: FrameBound,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameKind {
    Rows,
    Range,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameBound {
    UnboundedPreceding,
    Preceding(u64),
    CurrentRow,
    Following(u64),
    UnboundedFollowing,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BoundExpr {
    Column(u16),
    Literal(LiteralValue),
    /// The `i`-th aggregate result (only inside an aggregate select).
    AggregateRef(u16),
    /// The `i`-th group key (only inside an aggregate select).
    GroupKey(u16),
    /// The `i`-th window result (only inside a window select).
    WindowRef(u16),
    Unary {
        op: UnaryOp,
        expr: Box<BoundExpr>,
    },
    /// `CAST(x AS T)` / `accurateCast` (`025` FR-CH-057). The stored `domain`
    /// is the declared result type; `mode` selects error versus `NULL`.
    Cast {
        expr: Box<BoundExpr>,
        domain: ValueDomain,
        mode: spacestorage_query::relational::CastMode,
    },
    /// A scalar function call resolved through the one registry
    /// (`025` T172). `function` is the canonical registry spelling and
    /// `domain` is the registry-declared result type.
    Call {
        function: String,
        args: Vec<BoundExpr>,
        domain: ValueDomain,
    },
    Binary {
        op: BinaryOp,
        left: Box<BoundExpr>,
        right: Box<BoundExpr>,
    },
    Between {
        expr: Box<BoundExpr>,
        low: Box<BoundExpr>,
        high: Box<BoundExpr>,
        negated: bool,
    },
    InList {
        expr: Box<BoundExpr>,
        list: Vec<BoundExpr>,
        negated: bool,
    },
    /// An uncorrelated scalar subquery; lowering embeds the subplan.
    ScalarSubquery(Box<BoundStatement>),
    /// An uncorrelated `EXISTS` subquery.
    Exists {
        subquery: Box<BoundStatement>,
        negated: bool,
    },
}

pub fn bind(
    statement: &Statement<StatementKind>,
    descriptor: &ColumnarTableInfo,
    namespace: &str,
    database: &str,
) -> Result<BoundStatement, ClickHouseError> {
    match &statement.node {
        StatementKind::CreateTable(create) => {
            bind_create(create, descriptor, namespace, database, &SingleTable(descriptor))
        }
        StatementKind::DropTable(drop) => bind_drop(drop, descriptor, namespace, database),
        StatementKind::TruncateTable(truncate) => {
            bind_truncate(truncate, descriptor, namespace, database)
        }
        StatementKind::Insert(insert) => bind_insert(insert, descriptor, namespace, database),
        StatementKind::AlterTable(alter) => bind_alter(alter, descriptor, namespace, database),
        StatementKind::Select(select) => bind_select(select, descriptor, namespace, database),
        StatementKind::DescribeTable { .. }
        | StatementKind::ShowTables { .. }
        | StatementKind::ShowCreateTable { .. }
        | StatementKind::ShowColumns { .. }
        | StatementKind::ShowDatabases { .. }
        | StatementKind::ShowSettings { .. }
        | StatementKind::ShowProcesslist { .. }
        | StatementKind::ExistsTable { .. }
        | StatementKind::ExistsDatabase { .. } => bind_catalog(
            statement,
            &SingleTable(descriptor),
            namespace,
            database,
        ),
        StatementKind::Set { settings, span } => {
            bind_set_statement(settings, *span, namespace, database)
        }
        StatementKind::CreateView(create) => {
            bind_create_view(create, &SingleTable(descriptor), namespace, database)
        }
        StatementKind::CreateMaterializedView(create) => bind_create_materialized_view(
            create,
            &SingleTable(descriptor),
            namespace,
            database,
        ),
        StatementKind::CreateDictionary(_) | StatementKind::ReloadDictionary(_) => {
            bind_with(statement, &SingleTable(descriptor), namespace, database)
        }
        StatementKind::CreateIndex(_) => {
            bind_with(statement, &SingleTable(descriptor), namespace, database)
        }
        StatementKind::RenameTable { .. } | StatementKind::ExchangeTables { .. } => {
            bind_with(statement, &SingleTable(descriptor), namespace, database)
        }
        StatementKind::Explain { kind, statement } => {
            let bound = bind(statement, descriptor, namespace, database)?;
            Ok(BoundStatement {
                kind: BoundKind::Explain {
                    kind: *kind,
                    inner: Box::new(bound.clone()),
                    ast: crate::render::tree(statement),
                    syntax: crate::render::sql(statement),
                },
                table: bound.table,
                referenced_columns: bound.referenced_columns,
                format: bound.format,
                namespace: namespace.to_string(),
                database: database.to_string(),
            })
        }
    }
}

/// Bind against a resolver. Used by the handler (which can see every table) and
/// by the T147/T148/T150 gates; `bind` remains the single-descriptor entry.
pub fn bind_with<R: TableResolver>(
    statement: &Statement<StatementKind>,
    resolver: &R,
    namespace: &str,
    database: &str,
) -> Result<BoundStatement, ClickHouseError> {
    let bound = bind_with_inner(statement, resolver, namespace, database)?;
    // `025` W5 (`FR-CH-162`): `dictGet`-style calls are resolved while their
    // surrounding expression is bound, so a comparison or a function argument
    // sees the dictionary attribute's real domain rather than a placeholder.
    Ok(bound)
}

fn bind_with_inner<R: TableResolver>(
    statement: &Statement<StatementKind>,
    resolver: &R,
    namespace: &str,
    database: &str,
) -> Result<BoundStatement, ClickHouseError> {
    match &statement.node {
        StatementKind::Select(select) => bind_select_with(select, resolver, namespace, database),
        StatementKind::Explain { kind, statement } => {
            let bound = bind_with(statement, resolver, namespace, database)?;
            Ok(BoundStatement {
                kind: BoundKind::Explain {
                    kind: *kind,
                    inner: Box::new(bound.clone()),
                    ast: crate::render::tree(statement),
                    syntax: crate::render::sql(statement),
                },
                table: bound.table,
                referenced_columns: bound.referenced_columns,
                format: bound.format,
                namespace: namespace.to_string(),
                database: database.to_string(),
            })
        }
        StatementKind::CreateTable(create) => {
            let stub = descriptor_stub(
                namespace,
                create.name.database().unwrap_or(database),
                create.name.table(),
            );
            bind_create(create, &stub, namespace, database, resolver)
        }
        StatementKind::DropTable(drop) => {
            let database = drop.name.database().unwrap_or(database);
            // `025` W5 `T201`: `DROP VIEW`/`DROP DICTIONARY` validate the live
            // engine so a wrong-kind statement cannot delete another object
            // kind. A missing object stays the engine's `IF EXISTS`/`60` case.
            if !matches!(drop.object, DropObject::Table) {
                match resolver.resolve(database, drop.name.table()) {
                    Ok(live) => validate_drop_object(drop.object, &live)?,
                    Err(error) if error.code == crate::refusal::UNKNOWN_TABLE => {}
                    Err(error) => return Err(error),
                }
            }
            let stub = descriptor_stub(namespace, database, drop.name.table());
            bind_drop(drop, &stub, namespace, database)
        }
        StatementKind::TruncateTable(truncate) => {
            // `T192`: resolve the live object when it exists so a `View` or
            // `MaterializedView` is refused by name at bind, not truncated as
            // if it owned parts. A missing table keeps the stub so the engine
            // still owns `IF EXISTS` and the `60` refusal.
            let database = truncate.name.database().unwrap_or(database);
            let descriptor = match resolver.resolve(database, truncate.name.table()) {
                Ok(descriptor) => descriptor,
                Err(error) if error.code == crate::refusal::UNKNOWN_TABLE => {
                    descriptor_stub(namespace, database, truncate.name.table())
                }
                Err(error) => return Err(error),
            };
            bind_truncate(truncate, &descriptor, namespace, database)
        }
        StatementKind::Insert(insert) => {
            let database = insert.table.database().unwrap_or(database);
            let descriptor = resolver.resolve(database, insert.table.table())?;
            bind_insert_with(insert, &descriptor, resolver, namespace, database)
        }
        StatementKind::AlterTable(alter) => {
            let database = alter.name.database().unwrap_or(database);
            let descriptor = resolver.resolve(database, alter.name.table())?;
            bind_alter_with(alter, &descriptor, namespace, database, resolver)
        }
        StatementKind::DescribeTable { .. }
        | StatementKind::ShowTables { .. }
        | StatementKind::ShowCreateTable { .. }
        | StatementKind::ShowColumns { .. }
        | StatementKind::ShowDatabases { .. }
        | StatementKind::ShowSettings { .. }
        | StatementKind::ShowProcesslist { .. }
        | StatementKind::ExistsTable { .. }
        | StatementKind::ExistsDatabase { .. } => {
            bind_catalog(statement, resolver, namespace, database)
        }
        StatementKind::Set { settings, span } => {
            bind_set_statement(settings, *span, namespace, database)
        }
        StatementKind::CreateView(create) => {
            bind_create_view(create, resolver, namespace, database)
        }
        StatementKind::CreateMaterializedView(create) => {
            bind_create_materialized_view(create, resolver, namespace, database)
        }
        StatementKind::CreateDictionary(create) => {
            bind_create_dictionary(create, resolver, namespace, database)
        }
        StatementKind::ReloadDictionary(reload) => {
            bind_reload_dictionary(reload, resolver, namespace, database)
        }
        StatementKind::CreateIndex(create) => {
            bind_create_index(create, resolver, namespace, database)
        }
        StatementKind::RenameTable { pairs, object, .. } => {
            bind_rename(pairs, *object, resolver, namespace, database)
        }
        StatementKind::ExchangeTables { first, second, .. } => {
            bind_exchange(first, second, resolver, namespace, database)
        }
    }
}

fn descriptor_stub(namespace: &str, database: &str, table: &str) -> ColumnarTableInfo {
    ColumnarTableInfo {
        table_id: uuid::Uuid::nil(),
        namespace: namespace.to_string(),
        database: database.to_string(),
        name: table.to_string(),
        engine: "MergeTree".into(),
        columns: Vec::new(),
        order_by: Vec::new(),
        primary_key: Vec::new(),
        partition_by: PartitionSpec::None,
        schema_version: 1,
        index_granularity: 8192,
        settings: BTreeMap::new(),
        create_query: String::new(),
        sample_by: None,
        source: TableSource::User {
            database: database.to_string(),
            table: table.to_string(),
        },
    }
}
// -- catalog statements (T158b) ------------------------------------------

/// Columns of `DESCRIBE`/`SHOW COLUMNS`, in ClickHouse order.
fn describe_columns() -> Vec<(String, ValueDomain)> {
    const NAMES: [&str; 7] = [
        "name",
        "type",
        "default_type",
        "default_expression",
        "comment",
        "codec_expression",
        "ttl_expression",
    ];
    NAMES
        .iter()
        .map(|name| ((*name).to_string(), ValueDomain::Utf8))
        .collect()
}

fn describe_rows(info: &ColumnarTableInfo) -> Vec<Vec<LiteralValue>> {
    info.columns
        .iter()
        .map(|column| {
            vec![
                LiteralValue::String(column.name.clone()),
                LiteralValue::String(spacestorage_query::columnar_ir::clickhouse_type_name(
                    column.domain.clone(),
                )),
                LiteralValue::String(if column.default.is_some() {
                    "DEFAULT".into()
                } else {
                    String::new()
                }),
                LiteralValue::String(column.default.clone().unwrap_or_default()),
                LiteralValue::String(column.comment.clone().unwrap_or_default()),
                LiteralValue::String(if column.codec.is_some() {
                    column.codec_sql()
                } else {
                    String::new()
                }),
                LiteralValue::String(String::new()),
            ]
        })
        .collect()
}

fn single_string_columns(name: &str) -> Vec<(String, ValueDomain)> {
    vec![(name.to_string(), ValueDomain::Utf8)]
}

fn single_uint8_columns(name: &str) -> Vec<(String, ValueDomain)> {
    vec![(name.to_string(), ValueDomain::Uint8)]
}

fn catalog_bound(
    output: CatalogOutput,
    table: ColumnarTableInfo,
    namespace: &str,
    database: &str,
) -> BoundStatement {
    BoundStatement {
        kind: BoundKind::Catalog { output },
        table,
        referenced_columns: Vec::new(),
        format: None,
        namespace: namespace.to_string(),
        database: database.to_string(),
    }
}

fn bind_catalog<R: TableResolver>(
    statement: &Statement<StatementKind>,
    resolver: &R,
    namespace: &str,
    database: &str,
) -> Result<BoundStatement, ClickHouseError> {
    match &statement.node {
        StatementKind::DescribeTable { name, .. } | StatementKind::ShowColumns { name, .. } => {
            let target = name.database().unwrap_or(database);
            let info = resolver.resolve(target, name.table())?;
            Ok(catalog_bound(
                CatalogOutput {
                    statement: if matches!(statement.node, StatementKind::DescribeTable { .. }) {
                        CatalogStatement::Describe
                    } else {
                        CatalogStatement::ShowColumns
                    },
                    columns: describe_columns(),
                    rows: describe_rows(&info),
                },
                info,
                namespace,
                database,
            ))
        }
        StatementKind::ShowCreateTable { name, .. } => {
            let target = name.database().unwrap_or(database);
            let info = resolver.resolve(target, name.table())?;
            Ok(catalog_bound(
                CatalogOutput {
                    statement: CatalogStatement::ShowCreateTable,
                    columns: single_string_columns("statement"),
                    rows: vec![vec![LiteralValue::String(format_create_table(&info))]],
                },
                info,
                namespace,
                database,
            ))
        }
        StatementKind::ShowTables { database: from, .. } => {
            let tables = resolver.list_tables()?;
            let rows = tables
                .into_iter()
                .filter(|table| from.as_ref().is_none_or(|db| table.database.eq_ignore_ascii_case(&db.name)))
                .map(|table| vec![LiteralValue::String(table.name)])
                .collect();
            Ok(catalog_bound(
                CatalogOutput {
                    statement: CatalogStatement::ShowTables,
                    columns: single_string_columns("name"),
                    rows,
                },
                descriptor_stub(namespace, database, "tables"),
                namespace,
                database,
            ))
        }
        StatementKind::ShowDatabases { .. } => {
            let rows = resolver
                .list_databases()?
                .into_iter()
                .map(|name| vec![LiteralValue::String(name)])
                .collect();
            Ok(catalog_bound(
                CatalogOutput {
                    statement: CatalogStatement::ShowDatabases,
                    columns: single_string_columns("name"),
                    rows,
                },
                descriptor_stub(namespace, database, "databases"),
                namespace,
                database,
            ))
        }
        StatementKind::ShowSettings { .. } => Ok(catalog_bound(
            CatalogOutput {
                statement: CatalogStatement::ShowSettings,
                columns: Vec::new(),
                rows: Vec::new(),
            },
            descriptor_stub(namespace, "system", "settings"),
            namespace,
            database,
        )),
        StatementKind::ShowProcesslist { span } => Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            "SHOW PROCESSLIST is not implemented: system.processes does not exist",
            *span,
        )),
        StatementKind::ExistsTable { name, .. } => {
            let target = name.database().unwrap_or(database);
            let exists = match resolver.resolve(target, name.table()) {
                Ok(info) => {
                    return Ok(catalog_bound(
                        CatalogOutput {
                            statement: CatalogStatement::Exists,
                            columns: single_uint8_columns("result"),
                            rows: vec![vec![LiteralValue::UInt(1)]],
                        },
                        info,
                        namespace,
                        database,
                    ))
                }
                Err(error) if error.code == 60 => false,
                Err(error) => return Err(error),
            };
            debug_assert!(!exists);
            Ok(catalog_bound(
                CatalogOutput {
                    statement: CatalogStatement::Exists,
                    columns: single_uint8_columns("result"),
                    rows: vec![vec![LiteralValue::UInt(0)]],
                },
                descriptor_stub(namespace, target, name.table()),
                namespace,
                database,
            ))
        }
        StatementKind::ExistsDatabase { database: db, .. } => {
            let exists = resolver
                .list_databases()?
                .iter()
                .any(|name| name.eq_ignore_ascii_case(&db.name));
            Ok(catalog_bound(
                CatalogOutput {
                    statement: CatalogStatement::Exists,
                    columns: single_uint8_columns("result"),
                    rows: vec![vec![LiteralValue::UInt(u64::from(exists))]],
                },
                descriptor_stub(namespace, database, "databases"),
                namespace,
                database,
            ))
        }
        _ => Err(ClickHouseError::not_implemented(
            "catalog statement",
            statement.span,
        )),
    }
}

/// The `SHOW CREATE TABLE` text. The descriptor's stored `create_query` is
/// authoritative; a descriptor without one (a system or synthesized table) is
/// rendered from the same metadata instead of inventing a different table.
fn format_create_table(info: &ColumnarTableInfo) -> String {
    if !info.create_query.is_empty() {
        return info.create_query.clone();
    }
    let columns: Vec<String> = info
        .columns
        .iter()
        .map(|column| {
            format!(
                "{} {}",
                column.name,
                spacestorage_query::columnar_ir::clickhouse_type_name(column.domain.clone())
            )
        })
        .collect();
    let mut text = format!(
        "CREATE TABLE {}.{} ({}) ENGINE = {}",
        info.database,
        info.name,
        columns.join(", "),
        info.engine
    );
    if !info.order_by.is_empty() {
        text.push_str(&format!(" ORDER BY ({})", info.order_by.join(", ")));
    }
    if !info.primary_key.is_empty() {
        text.push_str(&format!(" PRIMARY KEY ({})", info.primary_key.join(", ")));
    }
    text
}

fn bind_set_statement(
    settings: &[Setting],
    span: Span,
    namespace: &str,
    database: &str,
) -> Result<BoundStatement, ClickHouseError> {
    let _ = span;
    Ok(BoundStatement {
        kind: BoundKind::Set {
            settings: bind_set(settings)?,
        },
        table: descriptor_stub(namespace, database, "settings"),
        referenced_columns: Vec::new(),
        format: None,
        namespace: namespace.to_string(),
        database: database.to_string(),
    })
}

/// Validate and canonicalise a `SET` list. Only documented session settings are
/// accepted; an unknown key or an out-of-range value is `36` naming it, never a
/// silent clamp and never an empty success.
pub fn bind_set(settings: &[Setting]) -> Result<BTreeMap<String, String>, ClickHouseError> {
    let mut resolved = BTreeMap::new();
    for setting in settings {
        let (_, values) = validate_settings(std::slice::from_ref(setting), false)?;
        for (name, value) in values {
            if spacestorage_query::clickhouse_settings::spec(&name).is_none() {
                return Err(ClickHouseError::bad_arguments(
                    format!("setting {} is not supported", setting.name.name),
                    setting.span,
                ));
            }
            resolved.insert(name, value);
        }
    }
    Ok(resolved)
}

// -- multi-source binder (T147/T148/T150) ---------------------------------

#[derive(Debug, Clone)]
struct ScopeColumn {
    relation: Option<String>,
    name: String,
    ordinal: u16,
    domain: ValueDomain,
    nullable: bool,
}

#[derive(Debug, Clone, Default)]
struct Scope {
    columns: Vec<ScopeColumn>,
}

impl Scope {
    fn width(&self) -> u16 {
        u16::try_from(self.columns.len()).unwrap_or(u16::MAX)
    }

    fn resolve(&self, name: &QualifiedName) -> Result<&ScopeColumn, ClickHouseError> {
        let column = name.table();
        let qualifier = name
            .parts
            .len()
            .checked_sub(2)
            .map(|index| name.parts[index].name.as_str());
        let mut matches = self.columns.iter().filter(|candidate| {
            candidate.name == column
                && qualifier
                    .map(|qualifier| candidate.relation.as_deref() == Some(qualifier))
                    .unwrap_or(true)
        });
        let first = matches
            .next()
            .ok_or_else(|| ClickHouseError::unknown_identifier(column, name.span))?;
        if matches.next().is_some() {
            return Err(ClickHouseError::bad_arguments(
                format!("column {column} is ambiguous across joined tables"),
                name.span,
            ));
        }
        Ok(first)
    }

    fn contains_name(&self, column: &str) -> bool {
        self.columns.iter().any(|candidate| candidate.name == column)
    }

    fn extend(&mut self, source: &BoundSource) {
        let relation = source
            .alias
            .clone()
            .unwrap_or_else(|| source.descriptor.name.clone());
        let offset = self.width();
        for column in &source.descriptor.columns {
            self.columns.push(ScopeColumn {
                relation: Some(relation.clone()),
                name: column.name.clone(),
                ordinal: offset.saturating_add(column.ordinal),
                domain: column.domain.clone(),
                nullable: column.nullable,
            });
        }
    }
}

struct MultiEnv<'a, R> {
    resolver: &'a R,
    namespace: &'a str,
    database: &'a str,
    ctes: &'a BTreeMap<String, BoundSelect>,
    /// How many view definitions have been expanded on this path
    /// (`FR-CH-155`). The bound is fixed so a cyclic or adversarial view chain
    /// refuses `48` instead of recursing without limit.
    view_depth: usize,
    /// The view names already expanded on this path, used to refuse a cycle by
    /// name rather than by a stack overflow.
    view_stack: Vec<String>,
    /// When set, reads inside this query are authorized as this principal (a
    /// definer view's owner). `None` means the caller.
    read_as: Option<String>,
}

/// The maximum number of nested view expansions (`T192`).
pub const MAX_VIEW_DEPTH: usize = 36;

fn bind_select_with<R: TableResolver>(
    select: &Select,
    resolver: &R,
    namespace: &str,
    database: &str,
) -> Result<BoundStatement, ClickHouseError> {
    bind_select_with_as(select, resolver, namespace, database, None)
}

/// Like [`bind_select_with`], but every inner read is authorized as `read_as`
/// (a view definer, `FR-CH-155`) instead of the caller.
fn bind_select_with_as<R: TableResolver>(
    select: &Select,
    resolver: &R,
    namespace: &str,
    database: &str,
    read_as: Option<String>,
) -> Result<BoundStatement, ClickHouseError> {
    let empty = BTreeMap::new();
    let env = MultiEnv {
        resolver,
        namespace,
        database,
        ctes: &empty,
        view_depth: 0,
        view_stack: Vec::new(),
        read_as,
    };
    bind_select_env(select, &env)
}

/// `SELECT <expr> [, …]` with no `FROM`: one synthetic row of constants.
fn bind_constant_select<R: TableResolver>(
    select: &Select,
    parent: &MultiEnv<'_, R>,
) -> Result<BoundStatement, ClickHouseError> {
    if !select.ctes.is_empty()
        || !select.joins.is_empty()
        || select.array_join.is_some()
        || !select.set_ops.is_empty()
        || select.prewhere.is_some()
        || select.filter.is_some()
        || !select.group_by.is_empty()
        || select.group_all
        || select.having.is_some()
        || !matches!(select.group_sets, GroupSet::None)
        || select.with_totals
    {
        return Err(ClickHouseError::syntax(
            "a constant SELECT may only list expressions",
            select.span,
        ));
    }
    let descriptor = descriptor_with_columns(&[]);
    let mut projection = Vec::new();
    for item in &select.projection {
        match item {
            SelectItem::Wildcard
            | SelectItem::WildcardExcept(_)
            | SelectItem::WildcardReplace(_)
            | SelectItem::Columns(_) => {
                return Err(ClickHouseError::syntax(
                    "SELECT * requires a FROM clause",
                    select.span,
                ));
            }
            SelectItem::Column { name, .. } => {
                return Err(ClickHouseError::unknown_identifier(&name.name, name.span));
            }
            SelectItem::Expression { expr, alias } => {
                if expr_has_subquery(expr) {
                    return Err(ClickHouseError::not_implemented(
                        "a subquery in a constant SELECT",
                        expr.span(),
                    ));
                }
                if projection_contains_aggregate(item) {
                    return Err(ClickHouseError::not_implemented(
                        "an aggregate in a constant SELECT without FROM",
                        select.span,
                    ));
                }
                let bound = bind_expr(expr, &descriptor)?;
                projection.push(BoundOutput {
                    expr: bound,
                    alias: alias.as_ref().map(|alias| alias.name.clone()),
                });
            }
        }
    }
    if projection.is_empty() {
        return Err(ClickHouseError::syntax(
            "a SELECT needs at least one column",
            select.span,
        ));
    }
    let mut order = Vec::new();
    for item in &select.order_by {
        let expr = match &item.expr {
            Expr::Literal(Literal::Integer(value), span) => {
                let position = usize::try_from(*value).unwrap_or(usize::MAX);
                if position == 0 || position > projection.len() {
                    return Err(ClickHouseError::bad_arguments(
                        format!("ORDER BY position {value} is out of range"),
                        *span,
                    ));
                }
                projection[position - 1].expr.clone()
            }
            _ => bind_expr(&item.expr, &descriptor)?,
        };
        order.push(BoundOrder::Source {
            expr,
            descending: item.direction == Direction::Desc,
        });
    }
    if select.offset.is_some() && select.limit.is_none() {
        return Err(ClickHouseError::bad_arguments(
            "OFFSET requires LIMIT",
            select.span,
        ));
    }
    let (_, settings) = validate_settings(&select.settings, false)?;
    let output_schema =
        legacy_output_schema(&projection, &[], &[], &descriptor);
    let bound = BoundSelect {
        projection,
        wildcard: false,
        distinct: false,
        prewhere: None,
        filter: None,
        group_by: Vec::new(),
        group_sets: GroupSet::None,
        with_totals: false,
        aggregates: Vec::new(),
        having: None,
        order,
        limit: select.limit,
        offset: select.offset.unwrap_or(0),
        with_ties: select.with_ties,
        settings,
        windows: Vec::new(),
        final_state: false,
        sample: None,
        source: None,
        joins: Vec::new(),
        semi_joins: Vec::new(),
        array_join: None,
        set_ops: Vec::new(),
        output_schema,
        table: descriptor.clone(),
    };
    Ok(BoundStatement {
        kind: BoundKind::Select(bound),
        table: descriptor,
        referenced_columns: Vec::new(),
        format: select.format,
        namespace: parent.namespace.to_string(),
        database: parent.database.to_string(),
    })
}

fn bind_select_env<R: TableResolver>(
    select: &Select,
    parent: &MultiEnv<'_, R>,
) -> Result<BoundStatement, ClickHouseError> {
    let resolver = parent.resolver;
    let namespace = parent.namespace;
    let database = parent.database;

    if matches!(select.from, FromSource::None) {
        return bind_constant_select(select, parent);
    }

    // A plain single-table SELECT with no CTE/join/union keeps the W1 binder,
    // but a view source always expands through the general path.
    if select.ctes.is_empty()
        && select.joins.is_empty()
        && select.array_join.is_none()
        && select.set_ops.is_empty()
        && !select_has_subquery(select)
        && !select_has_dictionary_call(select)
        && matches!(&select.from, FromSource::Table { alias: None, .. })
    {
        if let FromSource::Table { name, .. } = &select.from {
            let descriptor =
                resolver.resolve(name.database().unwrap_or(database), name.table())?;
            if !spacestorage_query::columnar_ir::is_virtual_engine(&descriptor.engine) {
                authorize_source_read(parent, &descriptor.database, &descriptor.name)?;
                return bind_select(select, &descriptor, namespace, database);
            }
        }
    }

    let mut ctes: BTreeMap<String, BoundSelect> = BTreeMap::new();
    for cte in &select.ctes {
        let bound = bind_select_env(&cte.query, parent)?;
        let BoundKind::Select(bound) = bound.kind else {
            unreachable!("a CTE is a SELECT");
        };
        ctes.insert(cte.name.name.clone(), bound);
    }
    let env = MultiEnv {
        resolver,
        namespace,
        database,
        ctes: &ctes,
        view_depth: parent.view_depth,
        view_stack: parent.view_stack.clone(),
        read_as: parent.read_as.clone(),
    };

    let first = bind_from_source(&select.from, &env)?;
    let (final_state, sample) = match &select.from {
        FromSource::Table {
            final_state,
            sample,
            ..
        } => (*final_state, *sample),
        _ => (false, None),
    };
    let mut scope = Scope::default();
    scope.extend(&first);
    let mut joins = Vec::new();
    for join in &select.joins {
        let right = bind_from_source(&join.source, &env)?;
        let left_width = scope.width();
        let mut combined = scope.clone();
        combined.extend(&right);
        let (on, residual, asof) = match &join.on {
            Some(expr) => split_join_condition(expr, &combined, &scope, left_width, join.kind)?,
            None => (Vec::new(), None, None),
        };
        let kind = match join.kind {
            JoinType::Inner => spacestorage_query::request::JoinKind::Inner,
            JoinType::Left => spacestorage_query::request::JoinKind::Left,
            JoinType::Right => spacestorage_query::request::JoinKind::Right,
            JoinType::Full => spacestorage_query::request::JoinKind::Full,
            JoinType::Cross => spacestorage_query::request::JoinKind::Cross,
            JoinType::LeftSemi => spacestorage_query::request::JoinKind::LeftSemi,
            JoinType::LeftAnti => spacestorage_query::request::JoinKind::LeftAnti,
            JoinType::Asof => spacestorage_query::request::JoinKind::Asof,
        };
        joins.push(BoundJoin {
            kind,
            right: right.clone(),
            on,
            residual,
            global: join.global,
            asof,
        });
        scope.extend(&right);
    }

    let array_join = match &select.array_join {
        Some(join) => Some(bind_array_join(join, &mut scope, &env)?),
        None => None,
    };

    let aggregate_mode = select.distinct
        || select.group_all
        || !select.group_by.is_empty()
        || select.having.is_some()
        || select
            .projection
            .iter()
            .any(|item| projection_contains_aggregate(item));

    let mut binder = MultiBinder {
        scope: &scope,
        env: &env,
        aggregates: Vec::new(),
        group_by: Vec::new(),
    };

    if aggregate_mode {
        let group_asts = group_by_asts(select);
        for expr in &group_asts {
            let (bound, _) = bind_multi_expr(expr, &scope, &env)?;
            if !binder.group_by.contains(&bound) {
                binder.group_by.push(bound);
            }
        }
    }

    let mut semi_joins = Vec::new();
    let prewhere = match &select.prewhere {
        Some(expr) => {
            let (bound, mut extra) = bind_multi_filter(expr, &scope, &env)?;
            semi_joins.append(&mut extra);
            Some(bound)
        }
        None => None,
    };
    let filter = match &select.filter {
        Some(expr) => {
            let (bound, mut extra) = bind_multi_filter(expr, &scope, &env)?;
            semi_joins.append(&mut extra);
            Some(bound)
        }
        None => None,
    };

    let mut projection = Vec::new();
    let mut wildcard = false;
    for item in &select.projection {
        match item {
            SelectItem::Wildcard => {
                wildcard = true;
                for column in &scope.columns {
                    projection.push(BoundOutput {
                        expr: BoundExpr::Column(column.ordinal),
                        alias: None,
                    });
                }
            }
            SelectItem::WildcardExcept(excluded) => {
                wildcard = true;
                for column in &scope.columns {
                    if excluded.iter().any(|name| name.name == column.name) {
                        continue;
                    }
                    projection.push(BoundOutput {
                        expr: BoundExpr::Column(column.ordinal),
                        alias: None,
                    });
                }
            }
            SelectItem::WildcardReplace(replacements) => {
                wildcard = true;
                for column in &scope.columns {
                    if let Some((expr, _)) = replacements
                        .iter()
                        .find(|(_, name)| name.name == column.name)
                    {
                        let bound = binder.bind_output_expr(expr)?;
                        projection.push(BoundOutput {
                            expr: bound,
                            alias: Some(column.name.clone()),
                        });
                    } else {
                        projection.push(BoundOutput {
                            expr: BoundExpr::Column(column.ordinal),
                            alias: None,
                        });
                    }
                }
            }
            SelectItem::Columns(matchers) => {
                wildcard = true;
                for column in &scope.columns {
                    if !column_matches(&column.name, matchers)? {
                        continue;
                    }
                    let expr = binder.output_expr(BoundExpr::Column(column.ordinal))?;
                    projection.push(BoundOutput {
                        expr,
                        alias: None,
                    });
                }
            }
            SelectItem::Column { name, alias } => {
                let column = scope.resolve(&QualifiedName {
                    parts: vec![
                        Ident {
                            name: name.name.clone(),
                            quoted: false,
                            span: name.span,
                        },
                    ],
                    span: name.span,
                })?;
                let expr = binder.output_expr(BoundExpr::Column(column.ordinal))?;
                projection.push(BoundOutput {
                    expr,
                    alias: alias.as_ref().map(|alias| alias.name.clone()),
                });
            }
            SelectItem::Expression { expr, alias } => {
                let bound = binder.bind_output_expr(expr)?;
                projection.push(BoundOutput {
                    expr: bound,
                    alias: alias.as_ref().map(|alias| alias.name.clone()),
                });
            }
        }
    }

    if select.distinct && binder.aggregates.is_empty() {
        binder.group_by = projection.iter().map(|output| output.expr.clone()).collect();
        binder.group_by.dedup();
        for output in &mut projection {
            if let Some(position) = binder
                .group_by
                .iter()
                .position(|key| key == &output.expr)
            {
                output.expr = BoundExpr::GroupKey(u16::try_from(position).unwrap_or(u16::MAX));
            }
        }
    }

    let having = match &select.having {
        Some(expr) => {
            let bound = binder.bind_output_expr(expr)?;
            Some(bound)
        }
        None => None,
    };

    let mut order = Vec::new();
    if aggregate_mode {
        for item in &select.order_by {
            let position = resolve_multi_output_position(&item.expr, &projection)?;
            let expr = projection
                .get(position as usize)
                .map(|output| output.expr.clone())
                .unwrap_or(BoundExpr::Literal(LiteralValue::UInt(1)));
            order.push(BoundOrder::Output {
                position,
                expr,
                descending: item.direction == Direction::Desc,
            });
        }
    } else {
        for item in &select.order_by {
            let expr = match &item.expr {
                Expr::Literal(Literal::Integer(value), span) => {
                    let position = usize::try_from(*value).unwrap_or(usize::MAX);
                    if position == 0 || position > projection.len() {
                        return Err(ClickHouseError::bad_arguments(
                            format!("ORDER BY position {value} is out of range"),
                            *span,
                        ));
                    }
                    projection[position - 1].expr.clone()
                }
                _ => {
                    let (bound, _) = bind_multi_expr(&item.expr, &scope, &env)?;
                    bound
                }
            };
            order.push(BoundOrder::Source {
                expr,
                descending: item.direction == Direction::Desc,
            });
        }
    }

    if select.offset.is_some() && select.limit.is_none() {
        return Err(ClickHouseError::bad_arguments(
            "OFFSET requires LIMIT",
            select.span,
        ));
    }
    let (_, settings) = validate_settings(&select.settings, false)?;

    let output_schema = output_schema(&projection, &binder.group_by, &binder.aggregates, &scope);
    let mut bound_select = BoundSelect {
        projection,
        wildcard,
        distinct: select.distinct,
        prewhere,
        filter,
        group_by: binder.group_by,
        group_sets: select.group_sets,
        with_totals: select.with_totals,
        aggregates: binder.aggregates,
        having,
        order,
        limit: select.limit,
        offset: select.offset.unwrap_or(0),
        with_ties: select.with_ties,
        settings,
        windows: Vec::new(),
        final_state,
        sample: sample.map(|sample| sample.fraction),
        source: Some(first.clone()),
        joins,
        semi_joins,
        array_join,
        set_ops: Vec::new(),
        output_schema,
        table: first.descriptor.clone(),
    };

    for arm in &select.set_ops {
        let arm_select = bind_select_env(&arm.select, &env)?;
        let BoundKind::Select(arm_bound) = arm_select.kind else {
            unreachable!("a set arm is a SELECT");
        };
        bound_select.set_ops.push(BoundSetOp {
            kind: arm.kind,
            select: Box::new(arm_bound),
        });
    }

    let referenced = referenced_global(&bound_select);
    Ok(BoundStatement {
        kind: BoundKind::Select(bound_select),
        table: first.descriptor.clone(),
        referenced_columns: referenced,
        format: select.format,
        namespace: namespace.to_string(),
        database: database.to_string(),
    })
}

/// Bind `[LEFT] ARRAY JOIN …` against the source/join scope (`T151`). The
/// joined column is replaced by its element in place, and an `AS alias` becomes
/// an appended scope column so later expressions can name it.
fn bind_array_join<R: TableResolver>(
    join: &crate::ast::ArrayJoin,
    scope: &mut Scope,
    env: &MultiEnv<'_, R>,
) -> Result<BoundArrayJoin, ClickHouseError> {
    let base_width = scope.width();
    let mut items = Vec::with_capacity(join.items.len());
    for item in &join.items {
        let (expr, _) = bind_multi_expr(&item.expr, scope, env)?;
        let domain = bound_domain(&expr, scope).ok_or_else(|| {
            ClickHouseError::bad_arguments(
                "ARRAY JOIN needs a column whose type is Array(T)",
                item.span,
            )
        })?;
        let element_domain = match domain.base_domain() {
            ValueDomain::Array { inner, .. } => (**inner).clone(),
            other => {
                return Err(ClickHouseError::bad_arguments(
                    format!(
                        "ARRAY JOIN needs an Array, got {}",
                        other.clickhouse_type_name()
                    ),
                    item.span,
                ))
            }
        };
        let target = match &expr {
            BoundExpr::Column(ordinal) if *ordinal < base_width => Some(*ordinal),
            _ => None,
        };
        if let Some(target) = target {
            if let Some(column) = scope
                .columns
                .iter_mut()
                .find(|column| column.ordinal == target)
            {
                column.domain = element_domain.clone();
            }
        }
        let alias_ordinal = match &item.alias {
            Some(alias) => {
                let ordinal = scope.width();
                scope.columns.push(ScopeColumn {
                    relation: None,
                    name: alias.name.clone(),
                    ordinal,
                    domain: element_domain.clone(),
                    nullable: false,
                });
                Some(ordinal)
            }
            None => None,
        };
        items.push(BoundArrayJoinItem {
            expr,
            element_domain,
            target,
            alias_ordinal,
            alias: item.alias.as_ref().map(|alias| alias.name.clone()),
        });
    }
    Ok(BoundArrayJoin {
        left: join.left,
        items,
    })
}

fn authorize_source_read<R: TableResolver>(
    env: &MultiEnv<'_, R>,
    database: &str,
    table: &str,
) -> Result<(), ClickHouseError> {
    let principal = env
        .read_as
        .as_deref()
        .or_else(|| env.resolver.principal());
    env.resolver
        .authorize_read_as(principal, database, table, false)
}

/// Expand one view definition through the one planner (`FR-CH-155`): parse the
/// stored query, bind it with the view's declared security context, and return
/// it as a derived source. Nothing is string-substituted and no second executor
/// is created.
fn expand_view_source<R: TableResolver>(
    view: ColumnarTableInfo,
    alias: Option<Ident>,
    env: &MultiEnv<'_, R>,
) -> Result<BoundSource, ClickHouseError> {
    let key = format!("{}.{}", view.database, view.name);
    if env.view_depth >= MAX_VIEW_DEPTH {
        return Err(ClickHouseError::new(
            NOT_IMPLEMENTED,
            format!(
                "view nesting exceeds the declared maximum of {MAX_VIEW_DEPTH} while expanding {key}"
            ),
        ));
    }
    if env.view_stack.iter().any(|name| name == &key) {
        let chain = env
            .view_stack
            .iter()
            .map(String::as_str)
            .chain(std::iter::once(key.as_str()))
            .collect::<Vec<_>>()
            .join(" -> ");
        return Err(ClickHouseError::new(
            NOT_IMPLEMENTED,
            format!("view cycle refused by name: {chain}"),
        ));
    }

    // Security is enforced before the stored query is read, so a definer that
    // no longer exists or lost its grant is refused by name.
    let sql = env.resolver.view_query(&view, env.namespace)?;
    let parsed = crate::parse(&sql).map_err(|error| {
        ClickHouseError::new(
            NOT_IMPLEMENTED,
            format!("view {key} has an invalid stored query: {}", error.message),
        )
    })?;
    let StatementKind::Select(select) = parsed.node else {
        return Err(ClickHouseError::new(
            NOT_IMPLEMENTED,
            format!("view {key} does not store a SELECT"),
        ));
    };

    let mut stack = env.view_stack.clone();
    stack.push(key);
    let read_as = match view
        .view_security()
        .unwrap_or(spacestorage_query::columnar_ir::ViewSecurity::Invoker)
    {
        spacestorage_query::columnar_ir::ViewSecurity::Definer(principal) => Some(principal),
        spacestorage_query::columnar_ir::ViewSecurity::Invoker => env.read_as.clone(),
    };
    let child = MultiEnv {
        resolver: env.resolver,
        namespace: env.namespace,
        database: &view.database,
        ctes: env.ctes,
        view_depth: env.view_depth + 1,
        view_stack: stack,
        read_as,
    };
    let bound = bind_select_env(&select, &child)?;
    let BoundKind::Select(bound) = bound.kind else {
        unreachable!("a view stores a SELECT");
    };
    let alias = Some(alias.unwrap_or_else(|| Ident {
        name: view.name.clone(),
        quoted: false,
        span: crate::span::Span::new(0, 0),
    }));
    Ok(source_from_select(bound, alias))
}

fn bind_from_source<R: TableResolver>(
    source: &FromSource,
    env: &MultiEnv<'_, R>,
) -> Result<BoundSource, ClickHouseError> {
    match source {
        FromSource::Table {
            name, alias, ..
        } => {
            if let Some(cte) = env.ctes.get(name.table()) {
                // `FROM cte` without an alias is qualified by the CTE name.
                let alias = alias.clone().or_else(|| {
                    Some(Ident {
                        name: name.table().to_string(),
                        quoted: false,
                        span: name.span,
                    })
                });
                return Ok(source_from_select(cte.clone(), alias));
            }
            let descriptor = env
                .resolver
                .resolve(name.database().unwrap_or(env.database), name.table())?;
            if spacestorage_query::columnar_ir::is_view_engine(&descriptor.engine) {
                return expand_view_source(descriptor, alias.clone(), env);
            }
            if spacestorage_query::columnar_ir::is_materialized_view_engine(&descriptor.engine) {
                return Err(ClickHouseError::new(
                    NOT_IMPLEMENTED,
                    format!(
                        "SELECT from MaterializedView {} is not supported: it has no own rows",
                        descriptor.name
                    ),
                ));
            }
            authorize_source_read(env, &descriptor.database, &descriptor.name)?;
            let width = u16::try_from(descriptor.columns.len()).unwrap_or(u16::MAX);
            Ok(BoundSource {
                alias: Some(
                    alias
                        .as_ref()
                        .map(|alias| alias.name.clone())
                        .unwrap_or_else(|| descriptor.name.clone()),
                ),
                descriptor,
                width,
                query: None,
                function: None,
            })
        }
        FromSource::TableFunction {
            name,
            args,
            alias,
        } => {
            let function = bind_table_function(name, args)?;
            let columns = function
                .columns
                .iter()
                .enumerate()
                .map(|(position, (name, domain))| ColumnDef {
                    name: name.clone(),
                    ordinal: position as u16,
                    domain: domain.clone(),
                    nullable: false,
                    default: None,
                    comment: None,
                    codec: None,
                })
                .collect::<Vec<_>>();
            let width = u16::try_from(columns.len()).unwrap_or(u16::MAX);
            let descriptor = descriptor_with_columns(&columns);
            Ok(BoundSource {
                alias: Some(
                    alias
                        .as_ref()
                        .map(|alias| alias.name.clone())
                        .unwrap_or_else(|| function.function.clone()),
                ),
                descriptor,
                width,
                query: None,
                function: Some(function),
            })
        }
        FromSource::Subquery { query, alias } => {
            let bound = bind_select_env(query, env)?;
            let BoundKind::Select(bound) = bound.kind else {
                unreachable!("a derived table is a SELECT");
            };
            Ok(source_from_select(bound, alias.clone()))
        }
        FromSource::None => Err(ClickHouseError::syntax(
            "a SELECT needs a FROM source",
            source.span(),
        )),
    }
}

fn source_from_select(select: BoundSelect, alias: Option<Ident>) -> BoundSource {
    let columns = select
        .output_schema
        .iter()
        .enumerate()
        .map(|(position, meta)| ColumnDef {
            name: meta.name.clone(),
            ordinal: position as u16,
            domain: meta.domain.clone(),
            nullable: meta.nullable,
            default: None,
            comment: None,
            codec: None,
        })
        .collect::<Vec<_>>();
    let width = u16::try_from(columns.len()).unwrap_or(u16::MAX);
    let descriptor = descriptor_with_columns(&columns);
    BoundSource {
        alias: Some(
            alias
                .map(|alias| alias.name)
                .unwrap_or_else(|| "subquery".into()),
        ),
        descriptor,
        width,
        query: Some(Box::new(select)),
        function: None,
    }
}

/// Resolve a safe table function (`FR-CH-180`). External names are refused
/// `48` by name before any row is produced; an unknown name is `46`.
fn bind_table_function(
    name: &QualifiedName,
    args: &[Expr],
) -> Result<BoundTableFunction, ClickHouseError> {
    use spacestorage_query::functions;
    let raw = name.table();
    let Some(def) = functions::table_function(raw) else {
        if let Some(external) = functions::external_table_function(raw) {
            return Err(ClickHouseError::at(
                NOT_IMPLEMENTED,
                format!("table function {external} reads outside the product and is refused"),
                name.span,
            ));
        }
        return Err(ClickHouseError::at(
            UNKNOWN_FUNCTION,
            format!("unknown table function {raw}"),
            name.span,
        ));
    };
    if let Some(message) = def.check_arity(args.len()) {
        return Err(ClickHouseError::at(BAD_ARGUMENTS, message, name.span));
    }
    match def.name {
        "numbers" | "numbers_mt" => bind_numbers(def.name, args, name.span),
        "values" => bind_values_table(args, name.span),
        "generateRandom" => bind_generate_random(args, name.span),
        other => Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            format!("table function {other} is registered but not lowered"),
            name.span,
        )),
    }
}

fn table_function_integer(expr: &Expr, span: crate::span::Span) -> Result<u64, ClickHouseError> {
    match expr {
        Expr::Literal(Literal::Integer(value), _) => u64::try_from(*value).map_err(|_| {
            ClickHouseError::at(
                BAD_ARGUMENTS,
                "a table-function row argument must be a non-negative integer",
                span,
            )
        }),
        _ => Err(ClickHouseError::at(
            BAD_ARGUMENTS,
            "a table-function row argument must be an integer literal",
            span,
        )),
    }
}

/// `numbers([start,] count[, step])` (`FR-CH-180`). The count is validated by
/// the executor against `spacestorage_max_table_function_rows`, so the binder
/// only fixes the three constants.
fn bind_numbers(
    function: &str,
    args: &[Expr],
    span: crate::span::Span,
) -> Result<BoundTableFunction, ClickHouseError> {
    let (start, count, step) = match args.len() {
        1 => (0, table_function_integer(&args[0], span)?, 1),
        2 => (
            table_function_integer(&args[0], span)?,
            table_function_integer(&args[1], span)?,
            1,
        ),
        3 => (
            table_function_integer(&args[0], span)?,
            table_function_integer(&args[1], span)?,
            table_function_integer(&args[2], span)?,
        ),
        _ => {
            return Err(ClickHouseError::at(
                BAD_ARGUMENTS,
                "numbers needs one to three arguments",
                span,
            ))
        }
    };
    if step == 0 {
        return Err(ClickHouseError::at(
            BAD_ARGUMENTS,
            "numbers step must not be zero",
            span,
        ));
    }
    Ok(BoundTableFunction {
        function: function.to_string(),
        columns: vec![("number".into(), ValueDomain::Uint64)],
        args: vec![
            LiteralValue::UInt(start),
            LiteralValue::UInt(count),
            LiteralValue::UInt(step),
        ],
        rows: Vec::new(),
    })
}

/// Split `'name Type'` into `(name, type text)`. A missing name uses `c1`, as
/// ClickHouse does for a one-column `values`/`generateRandom` spec.
fn parse_column_spec(
    text: &str,
    span: crate::span::Span,
) -> Result<(String, String), ClickHouseError> {
    if text.contains(',') {
        return Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            "a multi-column values/generateRandom spec is not implemented",
            span,
        ));
    }
    let text = text.trim();
    match text.split_once(char::is_whitespace) {
        Some((name, ty)) if !ty.trim().is_empty() => {
            Ok((name.trim().to_string(), ty.trim().to_string()))
        }
        _ => Ok(("c1".into(), text.to_string())),
    }
}

fn column_spec_domain(
    text: &str,
    span: crate::span::Span,
) -> Result<(String, ValueDomain), ClickHouseError> {
    let (name, ty) = parse_column_spec(text, span)?;
    let ty = crate::parser::types::parse_type_text(&ty, span)?;
    Ok((name, domain_for_type(ty)))
}

fn literal_string<'a>(
    expr: &'a Expr,
    span: crate::span::Span,
    what: &str,
) -> Result<&'a str, ClickHouseError> {
    match expr {
        Expr::Literal(Literal::String(text), _) => Ok(text),
        _ => Err(ClickHouseError::at(
            BAD_ARGUMENTS,
            format!("{what} needs a string literal"),
            span,
        )),
    }
}

/// `values('name Type', v, …)`: one column, every value constant and already
/// coerced to the declared type (`FR-CH-180`).
fn bind_values_table(
    args: &[Expr],
    span: crate::span::Span,
) -> Result<BoundTableFunction, ClickHouseError> {
    let Some(first) = args.first() else {
        return Err(ClickHouseError::at(
            BAD_ARGUMENTS,
            "values needs a type spec",
            span,
        ));
    };
    let spec = literal_string(first, span, "values")?;
    let (name, domain) = column_spec_domain(spec, span)?;
    let mut rows = Vec::with_capacity(args.len().saturating_sub(1));
    for arg in &args[1..] {
        let Expr::Literal(literal, _) = arg else {
            return Err(ClickHouseError::at(
                BAD_ARGUMENTS,
                "values only accepts constant rows",
                span,
            ));
        };
        let value = default_literal(literal, span)?;
        rows.push(vec![coerce_table_value(value, &domain, span)?]);
    }
    Ok(BoundTableFunction {
        function: "values".into(),
        columns: vec![(name, domain)],
        args: Vec::new(),
        rows,
    })
}

fn coerce_table_value(
    value: LiteralValue,
    domain: &ValueDomain,
    span: crate::span::Span,
) -> Result<LiteralValue, ClickHouseError> {
    use ValueDomain as V;
    if value.domain() == *domain {
        return Ok(value);
    }
    let coerced = match (domain, value) {
        (V::Uint8 | V::Uint16 | V::Uint32 | V::Uint64, LiteralValue::Int(inner))
            if inner >= 0 =>
        {
            Some(LiteralValue::UInt(inner as u64))
        }
        (V::Int8 | V::Int16 | V::Int32 | V::Int64, LiteralValue::UInt(inner))
            if inner <= i64::MAX as u64 =>
        {
            Some(LiteralValue::Int(inner as i64))
        }
        (V::Float32, LiteralValue::Float(inner)) => Some(LiteralValue::Float32(inner as f32)),
        (V::Float64, LiteralValue::Float(inner)) => Some(LiteralValue::Float(inner)),
        (V::Float64, LiteralValue::UInt(inner)) => Some(LiteralValue::Float(inner as f64)),
        (V::Float64, LiteralValue::Int(inner)) => Some(LiteralValue::Float(inner as f64)),
        (V::Float32, LiteralValue::UInt(inner)) => Some(LiteralValue::Float32(inner as f32)),
        (V::Float32, LiteralValue::Int(inner)) => Some(LiteralValue::Float32(inner as f32)),
        _ => None,
    };
    coerced.ok_or_else(|| {
        ClickHouseError::at(
            TYPE_MISMATCH,
            format!("values: a constant does not fit {}", domain.report_name()),
            span,
        )
    })
}

/// `generateRandom('name Type'[, count])` (`FR-CH-180`). The executor owns the
/// generator; only the declared type and count travel in the plan.
fn bind_generate_random(
    args: &[Expr],
    span: crate::span::Span,
) -> Result<BoundTableFunction, ClickHouseError> {
    let Some(first) = args.first() else {
        return Err(ClickHouseError::at(
            BAD_ARGUMENTS,
            "generateRandom needs a type spec",
            span,
        ));
    };
    let spec = literal_string(first, span, "generateRandom")?;
    let (name, domain) = column_spec_domain(spec, span)?;
    if !is_random_domain(&domain) {
        return Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            format!("generateRandom does not implement {}", domain.report_name()),
            span,
        ));
    }
    let count = match args.get(1) {
        Some(expr) => table_function_integer(expr, span)?,
        None => 1,
    };
    Ok(BoundTableFunction {
        function: "generateRandom".into(),
        columns: vec![(name, domain)],
        args: vec![LiteralValue::UInt(count)],
        rows: Vec::new(),
    })
}

fn is_random_domain(domain: &ValueDomain) -> bool {
    use ValueDomain as V;
    matches!(
        domain.base_domain(),
        V::Uint8
            | V::Uint16
            | V::Uint32
            | V::Uint64
            | V::Int8
            | V::Int16
            | V::Int32
            | V::Int64
            | V::Float32
            | V::Float64
            | V::Utf8
            | V::Bool
            | V::Date
            | V::DateTime
    )
}

fn descriptor_with_columns(columns: &[ColumnDef]) -> ColumnarTableInfo {
    ColumnarTableInfo {
        table_id: uuid::Uuid::nil(),
        namespace: String::new(),
        database: String::new(),
        name: String::new(),
        engine: "MergeTree".into(),
        columns: columns.to_vec(),
        order_by: Vec::new(),
        primary_key: Vec::new(),
        partition_by: PartitionSpec::None,
        schema_version: 1,
        index_granularity: 1,
        settings: BTreeMap::new(),
        create_query: String::new(),
        sample_by: None,
        source: TableSource::User {
            database: String::new(),
            table: String::new(),
        },
    }
}

struct MultiBinder<'a, 'b, R> {
    scope: &'a Scope,
    env: &'a MultiEnv<'b, R>,
    aggregates: Vec<BoundAggregate>,
    group_by: Vec<BoundExpr>,
}

impl<R: TableResolver> MultiBinder<'_, '_, R> {
    fn bind_output_expr(&mut self, expr: &Expr) -> Result<BoundExpr, ClickHouseError> {
        match expr {
            Expr::Function {
                name,
                params,
                args,
                distinct,
                ..
            } if is_aggregate_name(&name.name) => {
                let function = canonical_aggregate(&name.name);
                let limit = aggregate_limit(&function, params, name.span)?;
                let mut bound_args = Vec::new();
                for arg in args {
                    let (bound, _) = bind_multi_expr(arg, self.scope, self.env)?;
                    bound_args.push(bound);
                }
                let argument = bound_args
                    .first()
                    .and_then(|arg| bound_domain(arg, self.scope));
                let spelling = aggregate_parts(&function);
                let function = validate_state_consumer(
                    spelling.as_ref(),
                    &function,
                    argument.as_ref(),
                    name.span,
                )?
                .unwrap_or(function);
                let position = u16::try_from(self.aggregates.len())
                    .map_err(|_| ClickHouseError::bad_arguments("too many aggregate calls", name.span))?;
                self.aggregates.push(BoundAggregate {
                    function,
                    args: bound_args,
                    distinct: *distinct,
                    alias: None,
                    limit,
                });
                Ok(BoundExpr::AggregateRef(position))
            }
            Expr::Function { name, args, span, .. } if is_literal_constructor(&name.name) => Ok(
                BoundExpr::Literal(literal_constructor(&name.name, args, *span)?),
            ),
            Expr::Function { name, args, span, .. }
                if name.name.eq_ignore_ascii_case("toTypeName") =>
            {
                if args.len() != 1 {
                    return Err(ClickHouseError::bad_arguments(
                        "toTypeName takes exactly one argument",
                        *span,
                    ));
                }
                let (inner, _) = bind_multi_expr(&args[0], self.scope, self.env)?;
                to_type_name(bound_domain(&inner, self.scope), *span)
            }
            Expr::Function { name, args, span, .. }
                if name.name.eq_ignore_ascii_case("accurateCast")
                    || name.name.eq_ignore_ascii_case("accurateCastOrNull") =>
            {
                if args.len() != 2 {
                    return Err(ClickHouseError::bad_arguments(
                        "accurateCast takes an expression and a type name",
                        *span,
                    ));
                }
                let (inner, _) = bind_multi_expr(&args[0], self.scope, self.env)?;
                let ty = cast_type_argument(&args[1], *span)?;
                let mode = if name.name.eq_ignore_ascii_case("accurateCastOrNull") {
                    CastMode::AccurateOrNull
                } else {
                    CastMode::Accurate
                };
                bind_cast(inner, ty, mode, *span)
            }
            Expr::Function { name, args, span, .. } => {
                let mut bound_args = Vec::with_capacity(args.len());
                let mut domains = Vec::with_capacity(args.len());
                for arg in args {
                    let (bound, _) = bind_multi_expr(arg, self.scope, self.env)?;
                    domains.push(bound_domain(&bound, self.scope));
                    bound_args.push(bound);
                }
                if let Some((canonical, function)) =
                    spacestorage_query::functions::DictionaryFunction::lookup(&name.name)
                {
                    bind_dictionary_call(canonical, function, *span, bound_args, self.env)
                } else {
                    bind_scalar_call(&name.name, *span, bound_args, domains)
                }
            }
            _ => {
                let (bound, _) = bind_multi_expr(expr, self.scope, self.env)?;
                self.output_expr(bound)
            }
        }
    }

    fn output_expr(&self, expr: BoundExpr) -> Result<BoundExpr, ClickHouseError> {
        if self.group_by.is_empty() && self.aggregates.is_empty() {
            return Ok(expr);
        }
        match self.group_by.iter().position(|key| key == &expr) {
            Some(position) => Ok(BoundExpr::GroupKey(
                u16::try_from(position).unwrap_or(u16::MAX),
            )),
            None => Err(ClickHouseError::bad_arguments(
                "expression is neither aggregated nor in GROUP BY",
                crate::span::Span::new(0, 0),
            )),
        }
    }
}

fn bind_multi_filter<R: TableResolver>(
    expr: &Expr,
    scope: &Scope,
    env: &MultiEnv<'_, R>,
) -> Result<(BoundExpr, Vec<BoundJoin>), ClickHouseError> {
    let mut joins = Vec::new();
    let mut bound = None;
    for conjunct in split_ast_conjuncts(expr) {
        if let Expr::InSubquery {
            expr: subject,
            subquery,
            negated,
            span,
        } = conjunct
        {
            let (subject, _) = bind_multi_expr(subject, scope, env)?;
            let BoundExpr::Column(ordinal) = subject else {
                return Err(ClickHouseError::not_implemented(
                    "an IN subquery over a non-column expression",
                    *span,
                ));
            };
            let sub = bind_uncorrelated(subquery, scope, env, *span)?;
            let BoundKind::Select(sub) = sub.kind else {
                unreachable!("a subquery is a SELECT");
            };
            if sub.output_schema.len() != 1 {
                return Err(ClickHouseError::bad_arguments(
                    "an IN subquery must return exactly one column",
                    *span,
                ));
            }
            let right = source_from_select(sub, None);
            joins.push(BoundJoin {
                kind: if *negated {
                    spacestorage_query::request::JoinKind::LeftAnti
                } else {
                    spacestorage_query::request::JoinKind::LeftSemi
                },
                right,
                on: vec![(ordinal, 0)],
                residual: None,
                global: false,
                asof: None,
            });
            continue;
        }
        let (item, _) = bind_multi_expr(conjunct, scope, env)?;
        bound = Some(match bound {
            Some(left) => BoundExpr::Binary {
                op: BinaryOp::And,
                left: Box::new(left),
                right: Box::new(item),
            },
            None => item,
        });
    }
    Ok((bound.unwrap_or(BoundExpr::Literal(LiteralValue::UInt(1))), joins))
}

/// Relation names visible at the `SELECT` level: its `FROM`, its joins, and its
/// CTEs. A qualified column whose relation is in none of these is a candidate
/// reference to an enclosing query.
fn select_relations(select: &Select) -> Vec<String> {
    let mut relations: Vec<String> = select
        .ctes
        .iter()
        .map(|cte| cte.name.name.clone())
        .collect();
    let mut add = |source: &FromSource| match source {
        FromSource::Table {
            name, alias, ..
        } => relations.push(
            alias
                .as_ref()
                .map(|alias| alias.name.clone())
                .unwrap_or_else(|| name.table().to_string()),
        ),
        FromSource::Subquery { alias, .. } => {
            if let Some(alias) = alias {
                relations.push(alias.name.clone());
            }
        }
        FromSource::TableFunction {
            name, alias, ..
        } => relations.push(
            alias
                .as_ref()
                .map(|alias| alias.name.clone())
                .unwrap_or_else(|| name.table().to_string()),
        ),
        FromSource::None => {}
    };
    add(&select.from);
    for join in &select.joins {
        add(&join.source);
    }
    relations
}

/// The relation qualifier of a column name, matching `Scope::resolve`: the
/// second-to-last part of a two- or three-part name.
fn column_qualifier(name: &QualifiedName) -> Option<&str> {
    name.parts
        .len()
        .checked_sub(2)
        .map(|index| name.parts[index].name.as_str())
}

fn outer_has_relation(outer: &Scope, qualifier: &str) -> bool {
    outer
        .columns
        .iter()
        .any(|column| column.relation.as_deref() == Some(qualifier))
}

/// A qualified reference escapes every enclosing subquery scope and resolves
/// against the outer query: that is a correlated subquery.
fn correlated_qualifier(select: &Select, outer: &Scope) -> Option<String> {
    let mut stack = Vec::new();
    walk_select(select, &mut stack, outer)
}

fn walk_select(
    select: &Select,
    stack: &mut Vec<Vec<String>>,
    outer: &Scope,
) -> Option<String> {
    stack.push(select_relations(select));
    let found = walk_select_body(select, stack, outer);
    stack.pop();
    found
}

fn walk_select_body(
    select: &Select,
    stack: &mut Vec<Vec<String>>,
    outer: &Scope,
) -> Option<String> {
    // A CTE body is a sibling scope: it sees the other CTE names but not the
    // enclosing query's columns.
    for cte in &select.ctes {
        stack.push(select.ctes.iter().map(|c| c.name.name.clone()).collect());
        let found = walk_select(&cte.query, stack, outer);
        stack.pop();
        if found.is_some() {
            return found;
        }
    }
    for item in &select.projection {
        let found = match item {
            SelectItem::Expression { expr, .. } => walk_expr(expr, stack, outer),
            SelectItem::WildcardReplace(replacements) => replacements
                .iter()
                .find_map(|(expr, _)| walk_expr(expr, stack, outer)),
            SelectItem::Wildcard
            | SelectItem::WildcardExcept(_)
            | SelectItem::Columns(_)
            | SelectItem::Column { .. } => None,
        };
        if found.is_some() {
            return found;
        }
    }
    let expressions = select
        .prewhere
        .iter()
        .chain(select.filter.iter())
        .chain(select.group_by.iter())
        .chain(select.having.iter())
        .chain(select.order_by.iter().map(|item| &item.expr));
    for expr in expressions {
        if let Some(found) = walk_expr(expr, stack, outer) {
            return Some(found);
        }
    }
    for join in &select.joins {
        if let Some(found) = walk_expr_opt(join.on.as_ref(), stack, outer) {
            return Some(found);
        }
        if let FromSource::Subquery { query, .. } = &join.source {
            if let Some(found) = walk_select(query, stack, outer) {
                return Some(found);
            }
        }
    }
    if let FromSource::Subquery { query, .. } = &select.from {
        if let Some(found) = walk_select(query, stack, outer) {
            return Some(found);
        }
    }
    for arm in &select.set_ops {
        if let Some(found) = walk_select(&arm.select, stack, outer) {
            return Some(found);
        }
    }
    None
}

fn walk_expr_opt(
    expr: Option<&Expr>,
    stack: &mut Vec<Vec<String>>,
    outer: &Scope,
) -> Option<String> {
    expr.and_then(|expr| walk_expr(expr, stack, outer))
}

fn walk_expr(expr: &Expr, stack: &mut Vec<Vec<String>>, outer: &Scope) -> Option<String> {
    match expr {
        Expr::Column(name) => {
            let qualifier = column_qualifier(name)?;
            let local = stack
                .iter()
                .any(|level| level.iter().any(|relation| relation == qualifier));
            if !local && outer_has_relation(outer, qualifier) {
                return Some(qualifier.to_string());
            }
            None
        }
        Expr::Cast { expr, .. } => walk_expr(expr, stack, outer),
        Expr::Subquery(query, _) => walk_select(query, stack, outer),
        Expr::Exists { subquery, .. } => walk_select(subquery, stack, outer),
        Expr::Parameter { .. } => None,
        Expr::InSubquery {
            expr, subquery, ..
        } => walk_expr(expr, stack, outer)
            .or_else(|| walk_select(subquery, stack, outer)),
        Expr::Function { args, .. } => args
            .iter()
            .find_map(|arg| walk_expr(arg, stack, outer)),
        Expr::Unary { expr, .. } => walk_expr(expr, stack, outer),
        Expr::Binary { left, right, .. } => {
            walk_expr(left, stack, outer).or_else(|| walk_expr(right, stack, outer))
        }
        Expr::Between {
            expr, low, high, ..
        } => walk_expr(expr, stack, outer)
            .or_else(|| walk_expr(low, stack, outer))
            .or_else(|| walk_expr(high, stack, outer)),
        Expr::InList { expr, list, .. } => walk_expr(expr, stack, outer)
            .or_else(|| list.iter().find_map(|item| walk_expr(item, stack, outer))),
        Expr::Literal(..) => None,
    }
}

fn bind_uncorrelated<R: TableResolver>(
    subquery: &Select,
    outer: &Scope,
    env: &MultiEnv<'_, R>,
    span: crate::span::Span,
) -> Result<BoundStatement, ClickHouseError> {
    if correlated_qualifier(subquery, outer).is_some() {
        return Err(ClickHouseError::not_implemented(
            "a correlated subquery",
            span,
        ));
    }
    match bind_select_env(subquery, env) {
        Ok(bound) => Ok(bound),
        Err(error) => {
            // A reference to a name the subquery cannot resolve but the outer
            // scope owns is correlation. Any other unknown column keeps its
            // original `47` instead of being mislabelled as a subquery form.
            if error.code == crate::refusal::UNKNOWN_IDENTIFIER {
                let missing = error
                    .message
                    .rsplit_once(' ')
                    .map(|(_, name)| name.trim_matches(|c: char| !c.is_alphanumeric() && c != '_'))
                    .unwrap_or_default();
                let bare = missing.rsplit('.').next().unwrap_or(missing);
                if !bare.is_empty() && outer.contains_name(bare) {
                    return Err(ClickHouseError::not_implemented(
                        "a correlated subquery",
                        span,
                    ));
                }
            }
            Err(error)
        }
    }
}

fn bind_multi_expr<R: TableResolver>(
    expr: &Expr,
    scope: &Scope,
    env: &MultiEnv<'_, R>,
) -> Result<(BoundExpr, Vec<BoundJoin>), ClickHouseError> {
    let no_joins = Vec::new();
    Ok(match expr {
        Expr::Literal(literal, span) => {
            (BoundExpr::Literal(default_literal(literal, *span)?), no_joins)
        }
        Expr::Parameter { name, span, .. } => {
            return Err(ClickHouseError::at(
                BAD_ARGUMENTS,
                format!("parameter {} was not bound before name resolution", name.name),
                *span,
            ))
        }
        Expr::Column(name) => {
            let column = scope.resolve(name)?;
            (BoundExpr::Column(column.ordinal), no_joins)
        }
        Expr::Subquery(query, span) => {
            let bound = bind_uncorrelated(query, scope, env, *span)?;
            (BoundExpr::ScalarSubquery(Box::new(bound)), no_joins)
        }
        Expr::Exists {
            subquery,
            negated,
            span,
        } => {
            let bound = bind_uncorrelated(subquery, scope, env, *span)?;
            (
                BoundExpr::Exists {
                    subquery: Box::new(bound),
                    negated: *negated,
                },
                no_joins,
            )
        }
        Expr::InSubquery { .. } => {
            return Err(ClickHouseError::not_implemented(
                "an IN subquery outside a WHERE/HAVING conjunction",
                expr.span(),
            ))
        }
        Expr::Unary { op, expr, .. } => {
            let (inner, _) = bind_multi_expr(expr, scope, env)?;
            (
                BoundExpr::Unary {
                    op: *op,
                    expr: Box::new(inner),
                },
                no_joins,
            )
        }
        Expr::Cast { expr, ty, mode, span } => {
            let (inner, _) = bind_multi_expr(expr, scope, env)?;
            (bind_cast(inner, ty.clone(), *mode, *span)?, no_joins)
        }
        Expr::Binary {
            op,
            left,
            right,
            span,
        } => {
            let (left, _) = bind_multi_expr(left, scope, env)?;
            let (right, _) = bind_multi_expr(right, scope, env)?;
            let (left, right) = coerce_bound_binary(*op, left, right, scope, *span)?;
            (
                BoundExpr::Binary {
                    op: *op,
                    left: Box::new(left),
                    right: Box::new(right),
                },
                no_joins,
            )
        }
        Expr::Between {
            expr,
            low,
            high,
            negated,
            ..
        } => {
            let (subject, _) = bind_multi_expr(expr, scope, env)?;
            let (low, _) = bind_multi_expr(low, scope, env)?;
            let (high, _) = bind_multi_expr(high, scope, env)?;
            (
                BoundExpr::Between {
                    expr: Box::new(subject),
                    low: Box::new(low),
                    high: Box::new(high),
                    negated: *negated,
                },
                no_joins,
            )
        }
        Expr::InList {
            expr,
            list,
            negated,
            ..
        } => {
            let (subject, _) = bind_multi_expr(expr, scope, env)?;
            let mut bound_list = Vec::new();
            for item in list {
                let (bound, _) = bind_multi_expr(item, scope, env)?;
                bound_list.push(bound);
            }
            (
                BoundExpr::InList {
                    expr: Box::new(subject),
                    list: bound_list,
                    negated: *negated,
                },
                no_joins,
            )
        }
        Expr::Function { name, args, span, .. } => {
            let mut bound_args = Vec::with_capacity(args.len());
            let mut domains = Vec::with_capacity(args.len());
            for arg in args {
                let (bound, _) = bind_multi_expr(arg, scope, env)?;
                domains.push(bound_domain(&bound, scope));
                bound_args.push(bound);
            }
            let bound = if let Some((canonical, function)) =
                spacestorage_query::functions::DictionaryFunction::lookup(&name.name)
            {
                bind_dictionary_call(canonical, function, *span, bound_args, env)?
            } else {
                bind_scalar_call(&name.name, *span, bound_args, domains)?
            };
            (bound, no_joins)
        }
    })
}

fn coerce_bound_binary(
    op: BinaryOp,
    left: BoundExpr,
    right: BoundExpr,
    scope: &Scope,
    span: Span,
) -> Result<(BoundExpr, BoundExpr), ClickHouseError> {
    // A literal adopts the domain of the column it is compared with, exactly as
    // the single-table binder does. Without this, a join-scope predicate such
    // as `ta.uint64_column >= 1` leaves an untyped `Int` literal that the
    // executor refuses to compare with a `UInt64` domain.
    if op.is_comparison() {
        if matches!(right, BoundExpr::Literal(_)) {
            if let Some(domain) = bound_domain(&left, scope) {
                let right = coerce(right, domain, span)?;
                return Ok((left, right));
            }
        }
        if matches!(left, BoundExpr::Literal(_)) {
            if let Some(domain) = bound_domain(&right, scope) {
                let left = coerce(left, domain, span)?;
                return Ok((left, right));
            }
        }
    }
    Ok((left, right))
}

fn bound_domain(expr: &BoundExpr, scope: &Scope) -> Option<ValueDomain> {
    match expr {
        BoundExpr::Column(ordinal) => scope
            .columns
            .iter()
            .find(|column| column.ordinal == *ordinal)
            .map(|column| column.domain.clone()),
        BoundExpr::Literal(value) => Some(value.domain()),
        BoundExpr::Cast { domain, .. } => Some(domain.clone()),
        BoundExpr::Call { domain, .. } => Some(domain.clone()),
        _ => None,
    }
}

fn split_ast_conjuncts(expr: &Expr) -> Vec<&Expr> {
    match expr {
        Expr::Binary {
            op: BinaryOp::And,
            left,
            right,
            ..
        } => {
            let mut out = split_ast_conjuncts(left);
            out.extend(split_ast_conjuncts(right));
            out
        }
        other => vec![other],
    }
}

/// Whether the select needs the multi-source binder. A derived table, a
/// subquery expression, or a CTE in an otherwise single-table SELECT must not
/// fall through to the W1 binder, which cannot see other tables.
fn select_has_subquery(select: &Select) -> bool {
    select.ctes.iter().any(|cte| select_has_subquery(&cte.query))
        || from_source_has_subquery(&select.from)
        || select.joins.iter().any(|join| {
            from_source_has_subquery(&join.source)
                || join.on.as_ref().map(expr_has_subquery).unwrap_or(false)
        })
        || select.set_ops.iter().any(|arm| select_has_subquery(&arm.select))
        || select
            .projection
            .iter()
            .any(select_item_has_subquery)
        || select
            .prewhere
            .as_ref()
            .map(expr_has_subquery)
            .unwrap_or(false)
        || select
            .filter
            .as_ref()
            .map(expr_has_subquery)
            .unwrap_or(false)
        || select.group_by.iter().any(expr_has_subquery)
        || select
            .having
            .as_ref()
            .map(expr_has_subquery)
            .unwrap_or(false)
        || select
            .order_by
            .iter()
            .any(|item| expr_has_subquery(&item.expr))
}

fn from_source_has_subquery(source: &FromSource) -> bool {
    match source {
        FromSource::Subquery { .. } => true,
        FromSource::TableFunction { args, .. } => args.iter().any(expr_has_subquery),
        FromSource::Table { .. } | FromSource::None => false,
    }
}

fn select_item_has_subquery(item: &SelectItem) -> bool {
    match item {
        SelectItem::Wildcard
        | SelectItem::WildcardExcept(_)
        | SelectItem::Columns(_)
        | SelectItem::Column { .. } => false,
        SelectItem::WildcardReplace(replacements) => replacements
            .iter()
            .any(|(expr, _)| expr_has_subquery(expr)),
        SelectItem::Expression { expr, .. } => expr_has_subquery(expr),
    }
}

fn expr_has_subquery(expr: &Expr) -> bool {
    match expr {
        Expr::Subquery(..) | Expr::Exists { .. } | Expr::InSubquery { .. } => true,
        Expr::Literal(..) | Expr::Column(_) => false,
        Expr::Function { args, .. } => args.iter().any(expr_has_subquery),
        Expr::Unary { expr, .. } => expr_has_subquery(expr),
        Expr::Cast { expr, .. } => expr_has_subquery(expr),
        Expr::Binary { left, right, .. } => {
            expr_has_subquery(left) || expr_has_subquery(right)
        }
        Expr::Between {
            expr, low, high, ..
        } => expr_has_subquery(expr) || expr_has_subquery(low) || expr_has_subquery(high),
        Expr::InList { expr, list, .. } => {
            expr_has_subquery(expr) || list.iter().any(expr_has_subquery)
        }
        Expr::Parameter { .. } => false,
    }
}

/// `FR-CH-162`: a statement that names a `dictGet`-family call needs the
/// resolver-aware binder, because the single-descriptor fast path has no
/// dictionary catalog. Detecting it up front routes the whole statement through
/// the one general path instead of forcing a second binder for one expression.
fn select_has_dictionary_call(select: &Select) -> bool {
    select
        .ctes
        .iter()
        .any(|cte| select_has_dictionary_call(&cte.query))
        || from_source_has_dictionary_call(&select.from)
        || select.joins.iter().any(|join| {
            from_source_has_dictionary_call(&join.source)
                || join
                    .on
                    .as_ref()
                    .map(expr_has_dictionary_call)
                    .unwrap_or(false)
        })
        || select
            .set_ops
            .iter()
            .any(|arm| select_has_dictionary_call(&arm.select))
        || select
            .projection
            .iter()
            .any(select_item_has_dictionary_call)
        || select
            .prewhere
            .as_ref()
            .map(expr_has_dictionary_call)
            .unwrap_or(false)
        || select
            .filter
            .as_ref()
            .map(expr_has_dictionary_call)
            .unwrap_or(false)
        || select.group_by.iter().any(expr_has_dictionary_call)
        || select
            .having
            .as_ref()
            .map(expr_has_dictionary_call)
            .unwrap_or(false)
        || select
            .order_by
            .iter()
            .any(|item| expr_has_dictionary_call(&item.expr))
}

fn from_source_has_dictionary_call(source: &FromSource) -> bool {
    match source {
        FromSource::Subquery { query, .. } => select_has_dictionary_call(query),
        FromSource::TableFunction { args, .. } => {
            args.iter().any(expr_has_dictionary_call)
        }
        FromSource::Table { .. } | FromSource::None => false,
    }
}

fn select_item_has_dictionary_call(item: &SelectItem) -> bool {
    match item {
        SelectItem::Wildcard
        | SelectItem::WildcardExcept(_)
        | SelectItem::Columns(_)
        | SelectItem::Column { .. } => false,
        SelectItem::WildcardReplace(replacements) => replacements
            .iter()
            .any(|(expr, _)| expr_has_dictionary_call(expr)),
        SelectItem::Expression { expr, .. } => expr_has_dictionary_call(expr),
    }
}

fn expr_has_dictionary_call(expr: &Expr) -> bool {
    match expr {
        Expr::Function { name, params, args, .. } => {
            spacestorage_query::functions::DictionaryFunction::lookup(&name.name).is_some()
                || params.iter().chain(args.iter()).any(expr_has_dictionary_call)
        }
        Expr::Subquery(select, _) => select_has_dictionary_call(select),
        Expr::Exists { subquery, .. } => select_has_dictionary_call(subquery),
        Expr::InSubquery { expr, subquery, .. } => {
            expr_has_dictionary_call(expr) || select_has_dictionary_call(subquery)
        }
        Expr::Literal(..) | Expr::Column(_) | Expr::Parameter { .. } => false,
        Expr::Unary { expr, .. } => expr_has_dictionary_call(expr),
        Expr::Cast { expr, .. } => expr_has_dictionary_call(expr),
        Expr::Binary { left, right, .. } => {
            expr_has_dictionary_call(left) || expr_has_dictionary_call(right)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            expr_has_dictionary_call(expr)
                || expr_has_dictionary_call(low)
                || expr_has_dictionary_call(high)
        }
        Expr::InList { expr, list, .. } => {
            expr_has_dictionary_call(expr) || list.iter().any(expr_has_dictionary_call)
        }
    }
}

fn split_join_condition(
    expr: &Expr,
    combined: &Scope,
    left: &Scope,
    left_width: u16,
    kind: JoinType,
) -> Result<(Vec<(u16, u16)>, Option<BoundExpr>, Option<(u16, u16)>), ClickHouseError> {
    let empty_ctes = BTreeMap::new();
    let env = MultiEnv {
        resolver: &EmptyResolver,
        namespace: "",
        database: "",
        ctes: &empty_ctes,
        view_depth: 0,
        view_stack: Vec::new(),
        read_as: None,
    };
    let _ = &env;
    let mut on = Vec::new();
    let mut asof = None;
    let mut residual = Vec::new();
    for conjunct in split_ast_conjuncts(expr) {
        let (bound, _) = bind_multi_expr(conjunct, combined, &env)?;
        let mut consumed = false;
        if let BoundExpr::Binary {
            op: BinaryOp::Eq,
            left,
            right,
        } = &bound
        {
            match (left.as_ref(), right.as_ref()) {
                (BoundExpr::Column(a), BoundExpr::Column(b))
                    if *a < left_width && *b >= left_width =>
                {
                    on.push((*a, b.saturating_sub(left_width)));
                    consumed = true;
                }
                (BoundExpr::Column(a), BoundExpr::Column(b))
                    if *b < left_width && *a >= left_width =>
                {
                    on.push((*b, a.saturating_sub(left_width)));
                    consumed = true;
                }
                _ => {}
            }
        }
        if !consumed && kind == JoinType::Asof {
            if let BoundExpr::Binary {
                op: BinaryOp::GtEq,
                left,
                right,
            } = &bound
            {
                if let (BoundExpr::Column(a), BoundExpr::Column(b)) =
                    (left.as_ref(), right.as_ref())
                {
                    if *a < left_width && *b >= left_width {
                        asof = Some((*a, b.saturating_sub(left_width)));
                        consumed = true;
                    }
                }
            }
        }
        if !consumed {
            residual.push(bound);
        }
    }
    let residual = residual.into_iter().reduce(|left, right| BoundExpr::Binary {
        op: BinaryOp::And,
        left: Box::new(left),
        right: Box::new(right),
    });
    let _ = left;
    Ok((on, residual, asof))
}

struct EmptyResolver;
impl TableResolver for EmptyResolver {
    fn resolve(&self, _database: &str, table: &str) -> Result<ColumnarTableInfo, ClickHouseError> {
        Err(ClickHouseError::unknown_table(table, None))
    }
}

fn resolve_multi_output_position(
    expr: &Expr,
    projection: &[BoundOutput],
) -> Result<u16, ClickHouseError> {
    match expr {
        Expr::Literal(Literal::Integer(value), span) => {
            let position = usize::try_from(*value).unwrap_or(usize::MAX);
            if position == 0 || position > projection.len() {
                return Err(ClickHouseError::bad_arguments(
                    format!("ORDER BY position {value} is out of range"),
                    *span,
                ));
            }
            Ok(u16::try_from(position - 1).unwrap_or(u16::MAX))
        }
        Expr::Column(name) => projection
            .iter()
            .position(|output| {
                output.alias.as_deref() == Some(name.table())
                    || matches!(&output.expr, BoundExpr::Column(_))
            })
            .map(|position| u16::try_from(position).unwrap_or(u16::MAX))
            .ok_or_else(|| ClickHouseError::unknown_identifier(name.table(), name.span)),
        _ => Err(ClickHouseError::bad_arguments(
            "ORDER BY expression must be a column or position",
            expr.span(),
        )),
    }
}

fn output_schema(
    projection: &[BoundOutput],
    group_by: &[BoundExpr],
    aggregates: &[BoundAggregate],
    scope: &Scope,
) -> Vec<spacestorage_query::capability::ColumnMeta> {
    let group_domains: Vec<ValueDomain> = group_by
        .iter()
        .map(|expr| bound_domain(expr, scope).unwrap_or(ValueDomain::Uint64))
        .collect();
    let agg_domains: Vec<ValueDomain> = aggregates
        .iter()
        .map(|call| {
            let argument = call
                .args
                .first()
                .and_then(|arg| bound_domain(arg, scope))
                .unwrap_or(ValueDomain::Uint64);
            aggregate_result_domain(&call.function, argument)
        })
        .collect();
    projection
        .iter()
        .map(|output| {
            let name = output
                .alias
                .clone()
                .or_else(|| match &output.expr {
                    BoundExpr::Column(ordinal) => scope
                        .columns
                        .iter()
                        .find(|column| column.ordinal == *ordinal)
                        .map(|column| column.name.clone()),
                    _ => None,
                })
                .unwrap_or_else(|| "expr".into());
            let domain = match &output.expr {
                BoundExpr::GroupKey(position) => group_domains
                    .get(*position as usize)
                    .cloned()
                    .unwrap_or(ValueDomain::Uint64),
                BoundExpr::AggregateRef(position) => agg_domains
                    .get(*position as usize)
                    .cloned()
                    .unwrap_or(ValueDomain::Uint64),
                other => bound_domain(other, scope).unwrap_or(ValueDomain::Uint64),
            };
            spacestorage_query::capability::ColumnMeta {
                name,
                domain,
                nullable: false,
            }
        })
        .collect()
}

/// Output schema for the W1 single-descriptor binder, so a plain SELECT can
/// still become a derived table or CTE.
fn legacy_output_schema(
    projection: &[BoundOutput],
    group_by: &[BoundExpr],
    aggregates: &[BoundAggregate],
    descriptor: &ColumnarTableInfo,
) -> Vec<spacestorage_query::capability::ColumnMeta> {
    let group_domains: Vec<ValueDomain> = group_by
        .iter()
        .map(|expr| expr_domain(expr, descriptor).unwrap_or(ValueDomain::Uint64))
        .collect();
    let agg_domains: Vec<ValueDomain> = aggregates
        .iter()
        .map(|call| {
            let argument = call
                .args
                .first()
                .and_then(|arg| expr_domain(arg, descriptor))
                .unwrap_or(ValueDomain::Uint64);
            aggregate_result_domain(&call.function, argument)
        })
        .collect();
    projection
        .iter()
        .map(|output| {
            let name = output
                .alias
                .clone()
                .or_else(|| match &output.expr {
                    BoundExpr::Column(ordinal) => descriptor
                        .columns
                        .iter()
                        .find(|column| column.ordinal == *ordinal)
                        .map(|column| column.name.clone()),
                    _ => None,
                })
                .unwrap_or_else(|| "expr".into());
            let domain = match &output.expr {
                BoundExpr::GroupKey(position) => group_domains
                    .get(*position as usize)
                    .cloned()
                    .unwrap_or(ValueDomain::Uint64),
                BoundExpr::AggregateRef(position) => agg_domains
                    .get(*position as usize)
                    .cloned()
                    .unwrap_or(ValueDomain::Uint64),
                other => expr_domain(other, descriptor).unwrap_or(ValueDomain::Uint64),
            };
            spacestorage_query::capability::ColumnMeta {
                name,
                domain,
                nullable: false,
            }
        })
        .collect()
}

fn split_aggregate_base(function: &str) -> &str {
    function
        .split_once('_')
        .map(|(base, _)| base)
        .unwrap_or(function)
}

/// The output domain of an aggregate call, given its first argument's domain.
/// `-Array` combinators consume the array and return the scalar family;
/// `groupArray` wraps its argument in a new `Array` (`T143`/`T166`).
/// `-State` produces an `AggregateFunction(base, …)` state and `-Merge` reads
/// one (`T168`).
fn aggregate_result_domain(function: &str, argument: ValueDomain) -> ValueDomain {
    if function.eq_ignore_ascii_case("finalizeAggregation") {
        return finalize_result_domain(argument);
    }
    let Some(parts) = aggregate_parts(function) else {
        return argument;
    };
    if parts.merge {
        return finalize_result_domain(argument);
    }
    let argument = if parts.array {
        aggregate_element_domain(&argument)
    } else {
        argument
    };
    if parts.state {
        let base = canonical_base(&parts.base).unwrap_or(&parts.base).to_string();
        let args = if base == "count" {
            Vec::new()
        } else {
            vec![argument]
        };
        return ValueDomain::AggregateFunction {
            function: base,
            args,
        };
    }
    if parts.base == "grouparray" {
        return ValueDomain::Array {
            depth: argument.composite_depth().saturating_add(1),
            inner: Box::new(argument),
        };
    }
    match parts.base.as_str() {
        "count" | "uniq" | "uniqexact" => ValueDomain::Uint64,
        "sum" => {
            let base = argument.base_domain();
            if matches!(base, ValueDomain::Float32 | ValueDomain::Float64) {
                ValueDomain::Float64
            } else if matches!(
                base,
                ValueDomain::Uint8
                    | ValueDomain::Uint16
                    | ValueDomain::Uint32
                    | ValueDomain::Uint64
            ) {
                ValueDomain::Uint64
            } else {
                ValueDomain::Int64
            }
        }
        "avg" | "quantile" | "median" | "stddevpop" | "varpop" => ValueDomain::Float64,
        _ => argument,
    }
}

/// The element domain of an `Array(T)`, or the domain itself for a scalar
/// (defensive: the binder already validated the argument type).
fn aggregate_element_domain(domain: &ValueDomain) -> ValueDomain {
    match domain.base_domain() {
        ValueDomain::Array { inner, .. } => (**inner).clone(),
        other => other.clone(),
    }
}

fn referenced_global(select: &BoundSelect) -> Vec<u16> {
    let mut set = BTreeSet::new();
    for output in &select.projection {
        collect_bound_columns(&output.expr, &mut set);
    }
    for key in &select.group_by {
        collect_bound_columns(key, &mut set);
    }
    for aggregate in &select.aggregates {
        for arg in &aggregate.args {
            collect_bound_columns(arg, &mut set);
        }
    }
    if let Some(filter) = &select.prewhere {
        collect_bound_columns(filter, &mut set);
    }
    if let Some(filter) = &select.filter {
        collect_bound_columns(filter, &mut set);
    }
    if let Some(having) = &select.having {
        collect_bound_columns(having, &mut set);
    }
    set.into_iter().collect()
}

fn collect_bound_columns(expr: &BoundExpr, out: &mut BTreeSet<u16>) {
    match expr {
        BoundExpr::Column(ordinal) => {
            out.insert(*ordinal);
        }
        BoundExpr::Unary { expr, .. } => collect_bound_columns(expr, out),
        BoundExpr::Cast { expr, .. } => collect_bound_columns(expr, out),
        BoundExpr::Call { args, .. } => {
            for arg in args {
                collect_bound_columns(arg, out);
            }
        }
        BoundExpr::Binary { left, right, .. } => {
            collect_bound_columns(left, out);
            collect_bound_columns(right, out);
        }
        BoundExpr::Between {
            expr, low, high, ..
        } => {
            collect_bound_columns(expr, out);
            collect_bound_columns(low, out);
            collect_bound_columns(high, out);
        }
        BoundExpr::InList { expr, list, .. } => {
            collect_bound_columns(expr, out);
            for item in list {
                collect_bound_columns(item, out);
            }
        }
        BoundExpr::Literal(_)
        | BoundExpr::GroupKey(_)
        | BoundExpr::AggregateRef(_)
        | BoundExpr::WindowRef(_)
        | BoundExpr::ScalarSubquery(_)
        | BoundExpr::Exists { .. } => {}
    }
}

fn bind_create(
    create: &CreateTable,
    descriptor: &ColumnarTableInfo,
    namespace: &str,
    database: &str,
    clusters: &dyn TableResolver,
) -> Result<BoundStatement, ClickHouseError> {
    check_table_name(&create.name, descriptor)?;
    let database = create
        .name
        .database()
        .unwrap_or(database)
        .to_string();
    let table = create.name.table().to_string();

    let mut seen = BTreeSet::new();
    let mut columns = Vec::new();
    for (ordinal, column) in create.columns.iter().enumerate() {
        if !seen.insert(column.name.name.clone()) {
            return Err(ClickHouseError::bad_arguments(
                format!("duplicate column {}", column.name.name),
                column.name.span,
            ));
        }
        let domain = domain_for_type(column.ty.clone());
        if matches!(domain, ValueDomain::FixedString { len } if len == 0) {
            return Err(ClickHouseError::bad_arguments(
                "FixedString length must be at least 1",
                column.span,
            ));
        }
        let ordinal = u16::try_from(ordinal).map_err(|_| {
            ClickHouseError::bad_arguments("too many columns", column.span)
        })?;
        let codec = resolve_codec(column.codec.as_ref(), &domain)?;
        columns.push(ColumnDef {
            name: column.name.name.clone(),
            ordinal,
            domain,
            nullable: false,
            default: column.default.as_ref().map(|literal| literal_text(literal)),
            comment: column.comment.clone(),
            codec,
        });
    }
    if columns.is_empty() {
        return Err(ClickHouseError::syntax(
            "a table needs at least one column",
            create.span,
        ));
    }

    let table_info = descriptor_table(&columns);
    let engine = validate_engine(create, &table_info, clusters, &database, &table)?;
    let sort_family = is_merge_tree_family(engine);

    if sort_family && create.order_by.is_empty() {
        return Err(ClickHouseError::syntax(
            "ORDER BY must name at least one column",
            create.span,
        ));
    }
    if !sort_family {
        // Engines without a sort key own none of the MergeTree-only clauses.
        if !create.order_by.is_empty() {
            return Err(engine_clause_refusal(engine, "ORDER BY", create.span));
        }
        if create.partition_by.is_some() {
            return Err(engine_clause_refusal(engine, "PARTITION BY", create.span));
        }
        if create.primary_key.is_some() {
            return Err(engine_clause_refusal(engine, "PRIMARY KEY", create.span));
        }
        if create.sample_by.is_some() {
            return Err(engine_clause_refusal(engine, "SAMPLE BY", create.span));
        }
        if !create.ttl.is_empty() {
            return Err(engine_clause_refusal(engine, "TTL", create.span));
        }
    }
    for key in &create.order_by {
        let column = find_column(&table_info, &key.name)
            .ok_or_else(|| ClickHouseError::unknown_identifier(&key.name, key.span))?;
        if column.domain.is_nullable() {
            return Err(ClickHouseError::bad_arguments(
                format!(
                    "Nullable column {} cannot be an ORDER BY key; allow_nullable_key is not supported",
                    key.name
                ),
                key.span,
            ));
        }
        if column.domain == ValueDomain::Float64 {
            return Err(ClickHouseError::bad_arguments(
                format!("Float64 column {} cannot be an ORDER BY key", key.name),
                key.span,
            ));
        }
    }
    if let Some(primary_key) = &create.primary_key {
        for key in primary_key {
            let column = find_column(&table_info, &key.name)
                .ok_or_else(|| ClickHouseError::unknown_identifier(&key.name, key.span))?;
            if column.domain.is_nullable() {
                return Err(ClickHouseError::bad_arguments(
                    format!(
                        "Nullable column {} cannot be a PRIMARY KEY; allow_nullable_key is not supported",
                        key.name
                    ),
                    key.span,
                ));
            }
            if column.domain == ValueDomain::Float64 {
                return Err(ClickHouseError::bad_arguments(
                    format!("Float64 column {} cannot be a PRIMARY KEY", key.name),
                    key.span,
                ));
            }
        }
        let prefix: Vec<&str> = create
            .order_by
            .iter()
            .take(primary_key.len())
            .map(|key| key.name.as_str())
            .collect();
        let wanted: Vec<&str> = primary_key.iter().map(|key| key.name.as_str()).collect();
        if prefix != wanted {
            return Err(ClickHouseError::bad_arguments(
                "PRIMARY KEY must be a prefix of ORDER BY",
                create.span,
            ));
        }
    }

    let partition_by = match &create.partition_by {
        None => PartitionSpec::None,
        Some(PartitionExpr::ToYYYYMM(column)) => {
            require_date_column(&table_info, column)?;
            PartitionSpec::ToYYYYMM {
                column: column.name.clone(),
            }
        }
        Some(PartitionExpr::ToYYYYMMDD(column)) => {
            require_date_column(&table_info, column)?;
            PartitionSpec::ToYYYYMMDD {
                column: column.name.clone(),
            }
        }
        Some(PartitionExpr::Column(column)) => {
            require_date_column(&table_info, column)?;
            PartitionSpec::Column {
                column: column.name.clone(),
            }
        }
    };

    let (index_granularity, settings) = validate_settings(&create.settings, true)?;

    // `FR-CH-082`: TTL runs against the declared time column and time zone.
    let timezone = settings
        .get("ttl_timezone")
        .cloned()
        .unwrap_or_else(|| "UTC".into());
    let ttl_clauses = resolve_ttl_clauses(&create.ttl, &table_info, &timezone)?;

    // `T152`/`FR-CH-118`: `SAMPLE BY` names the key the sampler hashes. ClickHouse
    // requires the key to be part of the primary key (here: `ORDER BY`) and to be
    // an integer column, so the hash is over a whole number.
    let sample_by = match &create.sample_by {
        None => None,
        Some(key) => {
            let column = find_column(&table_info, &key.name)
                .ok_or_else(|| ClickHouseError::unknown_identifier(&key.name, key.span))?;
            if !create.order_by.iter().any(|order| order.name == key.name) {
                return Err(ClickHouseError::bad_arguments(
                    format!("SAMPLE BY column {} must be part of ORDER BY", key.name),
                    key.span,
                ));
            }
            if !is_integer(&column.domain) {
                return Err(ClickHouseError::bad_arguments(
                    format!("SAMPLE BY column {} must be an integer", key.name),
                    key.span,
                ));
            }
            Some(column.name.clone())
        }
    };

    let mut info = ColumnarTableInfo {
        table_id: uuid::Uuid::nil(),
        namespace: namespace.to_string(),
        database: database.clone(),
        name: table.clone(),
        engine: engine.into(),
        columns,
        order_by: create.order_by.iter().map(|key| key.name.clone()).collect(),
        primary_key: create
            .primary_key
            .as_ref()
            .map(|keys| keys.iter().map(|key| key.name.clone()).collect())
            .unwrap_or_default(),
        partition_by,
        schema_version: 1,
        index_granularity,
        settings,
        create_query: String::new(),
        sample_by,
        source: TableSource::User {
            database: database.clone(),
            table: table.clone(),
        },
    };
    info.set_engine_args(
        &create
            .engine
            .args
            .iter()
            .map(EngineArg::render)
            .collect::<Vec<_>>(),
    );
    info.set_ttl_clauses(&ttl_clauses).map_err(|error| {
        ClickHouseError::bad_arguments(format!("TTL encoding failed: {error}"), create.span)
    })?;
    if !create.projections.is_empty() && !sort_family {
        return Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            format!(
                "PROJECTION is not implemented on engine {}",
                create.engine.name
            ),
            create.span,
        ));
    }
    let mut projection_names = BTreeSet::new();
    for clause in &create.projections {
        if !projection_names.insert(clause.name.name.to_ascii_lowercase()) {
            return Err(ClickHouseError::bad_arguments(
                format!("duplicate projection {}", clause.name.name),
                clause.name.span,
            ));
        }
        let def = bind_projection_def(&clause.name, &clause.query, &info, clause.span)?;
        info.set_projection_def(&def);
    }
    let referenced = info.columns.iter().map(|column| column.ordinal).collect();
    Ok(BoundStatement {
        kind: BoundKind::CreateTable {
            info: info.clone(),
            if_not_exists: create.if_not_exists,
        },
        table: info,
        referenced_columns: referenced,
        format: None,
        namespace: namespace.to_string(),
        database,
    })
}

/// `CREATE [OR REPLACE] VIEW … AS SELECT …` (`FR-CH-155`). The descriptor's
/// columns are the bound query's output schema, so `DESCRIBE`/`system.columns`
/// report the real columns without executing the view.
fn bind_create_view<R: TableResolver>(
    create: &CreateView,
    resolver: &R,
    namespace: &str,
    database: &str,
) -> Result<BoundStatement, ClickHouseError> {
    let target_database = create
        .name
        .database()
        .unwrap_or(database)
        .to_string();
    let table = create.name.table().to_string();

    let (security, definer) = if create.alter {
        // `ALTER TABLE view MODIFY QUERY` keeps the live view's security model.
        // Only a normal view has a stored query to replace; a materialized view
        // is refused by name instead of being rewritten without its trigger.
        let existing = resolver.resolve(&target_database, &table)?;
        if !spacestorage_query::columnar_ir::is_view_engine(&existing.engine) {
            return Err(ClickHouseError::new(
                NOT_IMPLEMENTED,
                format!(
                    "ALTER TABLE … MODIFY QUERY is not supported for {} {}",
                    existing.engine, existing.name
                ),
            ));
        }
        let definer = existing
            .settings
            .get(spacestorage_query::columnar_ir::VIEW_DEFINER_KEY)
            .cloned();
        match existing
            .settings
            .get(spacestorage_query::columnar_ir::VIEW_SECURITY_KEY)
            .map(String::as_str)
        {
            Some("definer") => {
                let Some(principal) = definer else {
                    return Err(ClickHouseError::new(
                        NOT_IMPLEMENTED,
                        format!("view {table} declares a definer it did not store"),
                    ));
                };
                (
                    spacestorage_query::columnar_ir::ViewSecurity::Definer(principal.clone()),
                    Some(principal),
                )
            }
            _ => (spacestorage_query::columnar_ir::ViewSecurity::Invoker, None),
        }
    } else {
        match &create.security {
            ViewSecurity::Invoker => (spacestorage_query::columnar_ir::ViewSecurity::Invoker, None),
            ViewSecurity::Definer { principal } => {
                if !resolver.principal_exists(principal) {
                    return Err(ClickHouseError::new(
                        crate::refusal::ACCESS_DENIED,
                        format!("definer {principal} of view {table} does not exist"),
                    ));
                }
                // The definer must already hold the read grant it will be trusted
                // with, so a view cannot be created to launder a privilege.
                resolver.authorize_read_as(
                    Some(principal),
                    &target_database,
                    &table,
                    false,
                )?;
                (
                    spacestorage_query::columnar_ir::ViewSecurity::Definer(principal.clone()),
                    Some(principal.clone()),
                )
            }
        }
    };

    // The stored query is bound under the declared security model: an invoker
    // view binds as the caller, a definer view binds as the definer.
    let bound = bind_select_with_as(
        &create.query,
        resolver,
        namespace,
        database,
        definer.clone(),
    )?;
    let BoundKind::Select(select) = bound.kind else {
        unreachable!("a view query is a SELECT");
    };
    let columns = output_columns(&select.output_schema, create.span)?;
    let query_sql = crate::render::select_sql(&create.query);

    let mut info = ColumnarTableInfo {
        table_id: uuid::Uuid::nil(),
        namespace: namespace.to_string(),
        database: target_database.clone(),
        name: table.clone(),
        engine: spacestorage_query::columnar_ir::VIEW_ENGINE.into(),
        columns,
        order_by: Vec::new(),
        primary_key: Vec::new(),
        partition_by: PartitionSpec::None,
        schema_version: 1,
        index_granularity: 8192,
        settings: BTreeMap::new(),
        create_query: String::new(),
        sample_by: None,
        source: TableSource::User {
            database: target_database.clone(),
            table: table.clone(),
        },
    };
    info.settings.insert(
        spacestorage_query::columnar_ir::VIEW_QUERY_KEY.into(),
        query_sql.clone(),
    );
    match &security {
        spacestorage_query::columnar_ir::ViewSecurity::Invoker => {
            info.settings.insert(
                spacestorage_query::columnar_ir::VIEW_SECURITY_KEY.into(),
                "invoker".into(),
            );
        }
        spacestorage_query::columnar_ir::ViewSecurity::Definer(_) => {
            info.settings.insert(
                spacestorage_query::columnar_ir::VIEW_SECURITY_KEY.into(),
                "definer".into(),
            );
            if let Some(principal) = &definer {
                info.settings.insert(
                    spacestorage_query::columnar_ir::VIEW_DEFINER_KEY.into(),
                    principal.clone(),
                );
            }
        }
    }
    info.create_query = view_create_text(
        &target_database,
        &table,
        create.or_replace,
        create.if_not_exists,
        &security,
        &query_sql,
    );

    Ok(BoundStatement {
        kind: BoundKind::CreateView {
            info: info.clone(),
            if_not_exists: create.if_not_exists,
            or_replace: create.or_replace,
        },
        table: info,
        referenced_columns: Vec::new(),
        format: None,
        namespace: namespace.to_string(),
        database: target_database,
    })
}

/// `CREATE MATERIALIZED VIEW … TO target AS SELECT …` (`FR-CH-156/158`). Only
/// one source table is supported: the trigger is per source block, and the
/// stored plan is executed over that block's rows.
fn bind_create_materialized_view<R: TableResolver>(
    create: &CreateMaterializedView,
    resolver: &R,
    namespace: &str,
    database: &str,
) -> Result<BoundStatement, ClickHouseError> {
    let target_database = create.to.database().unwrap_or(database).to_string();
    let target_table = create.to.table().to_string();
    let view_database = create.name.database().unwrap_or(database).to_string();
    let view_table = create.name.table().to_string();

    let source_name = match &create.query.from {
        FromSource::Table { name, .. } => name,
        other => {
            return Err(ClickHouseError::at(
                NOT_IMPLEMENTED,
                "MATERIALIZED VIEW source must be exactly one table",
                other.span(),
            ))
        }
    };
    if !create.query.ctes.is_empty()
        || !create.query.joins.is_empty()
        || !create.query.set_ops.is_empty()
        || create.query.array_join.is_some()
        || select_has_subquery(&create.query)
    {
        return Err(ClickHouseError::new(
            NOT_IMPLEMENTED,
            "MATERIALIZED VIEW over more than one source table is not implemented",
        ));
    }
    let source_database = source_name.database().unwrap_or(database).to_string();
    let source_table = source_name.table().to_string();
    if source_database == target_database && source_table == target_table {
        return Err(ClickHouseError::new(
            NOT_IMPLEMENTED,
            format!(
                "MATERIALIZED VIEW target {target_database}.{target_table} must differ from its source"
            ),
        ));
    }
    if let Some(seconds) = create.refresh_every_seconds {
        if seconds == 0 {
            return Err(ClickHouseError::at(
                BAD_ARGUMENTS,
                "REFRESH EVERY needs a positive interval",
                create.span,
            ));
        }
    }

    let source = resolver.resolve(&source_database, &source_table)?;
    let target = resolver.resolve(&target_database, &target_table)?;
    if spacestorage_query::columnar_ir::is_virtual_engine(&source.engine) {
        return Err(ClickHouseError::new(
            NOT_IMPLEMENTED,
            format!("MATERIALIZED VIEW source {} is a {}", source.name, source.engine),
        ));
    }
    if spacestorage_query::columnar_ir::is_virtual_engine(&target.engine) {
        return Err(ClickHouseError::new(
            NOT_IMPLEMENTED,
            format!("MATERIALIZED VIEW target {} is a {}", target.name, target.engine),
        ));
    }
    if !is_merge_tree_family(&source.engine) || !is_merge_tree_family(&target.engine) {
        return Err(ClickHouseError::new(
            NOT_IMPLEMENTED,
            format!(
                "MATERIALIZED VIEW TO requires MergeTree source and target, found {} -> {}",
                source.engine, target.engine
            ),
        ));
    }

    let empty_ctes = BTreeMap::new();
    authorize_source_read(
        &MultiEnv {
            resolver,
            namespace,
            database,
            ctes: &empty_ctes,
            view_depth: 0,
            view_stack: Vec::new(),
            read_as: None,
        },
        &source_database,
        &source_table,
    )?;
    // The creator must hold the write grant on the target they are triggering.
    resolver.authorize_read_as(
        resolver.principal(),
        &target_database,
        &target_table,
        true,
    )?;

    let bound = bind_select_with(&create.query, resolver, namespace, database)?;
    let BoundKind::Select(select) = bound.kind else {
        unreachable!("a materialized view query is a SELECT");
    };
    if select.output_schema.len() != target.columns.len() {
        return Err(ClickHouseError::at(
            BAD_ARGUMENTS,
            format!(
                "MATERIALIZED VIEW query returns {} columns but target {} has {}",
                select.output_schema.len(),
                target_table,
                target.columns.len()
            ),
            create.span,
        ));
    }
    for (position, (meta, column)) in select
        .output_schema
        .iter()
        .zip(target.columns.iter())
        .enumerate()
    {
        if !domain_compatible(&column.domain, &meta.domain) {
            return Err(ClickHouseError::at(
                TYPE_MISMATCH,
                format!(
                    "MATERIALIZED VIEW position {} is {} but target column {} is {}",
                    position + 1,
                    meta.domain.report_name(),
                    column.name,
                    column.domain.report_name()
                ),
                create.span,
            ));
        }
    }

    let query_sql = crate::render::select_sql(&create.query);
    let mut info = ColumnarTableInfo {
        table_id: uuid::Uuid::nil(),
        namespace: namespace.to_string(),
        database: view_database.clone(),
        name: view_table.clone(),
        engine: spacestorage_query::columnar_ir::MATERIALIZED_VIEW_ENGINE.into(),
        columns: target.columns.clone(),
        order_by: Vec::new(),
        primary_key: Vec::new(),
        partition_by: PartitionSpec::None,
        schema_version: 1,
        index_granularity: 8192,
        settings: BTreeMap::new(),
        create_query: String::new(),
        sample_by: None,
        source: TableSource::User {
            database: view_database.clone(),
            table: view_table.clone(),
        },
    };
    info.settings.insert(
        spacestorage_query::columnar_ir::MV_SOURCE_KEY.into(),
        format!("{source_database}.{source_table}"),
    );
    info.settings.insert(
        spacestorage_query::columnar_ir::MV_TARGET_KEY.into(),
        format!("{target_database}.{target_table}"),
    );
    info.settings.insert(
        spacestorage_query::columnar_ir::MV_SELECT_KEY.into(),
        query_sql.clone(),
    );
    if let Some(seconds) = create.refresh_every_seconds {
        // `FR-CH-157`: a refreshable view is schedule-driven. The source key
        // stays on the descriptor because the refresh plan is built from it;
        // the insert path skips a view with a schedule, so the scheduler is the
        // only writer of the target.
        info.set_mv_refresh_seconds(seconds);
        info.set_mv_status(&spacestorage_query::dictionary::MvRefreshStatus::default())
            .map_err(|error| ClickHouseError::bad_arguments(error.to_string(), create.span))?;
    }
    info.create_query = match create.refresh_every_seconds {
        Some(seconds) => format!(
            "CREATE MATERIALIZED VIEW {view_database}.{view_table} REFRESH EVERY {seconds} \
             SECOND TO {target_database}.{target_table} AS {query_sql}"
        ),
        None => format!(
            "CREATE MATERIALIZED VIEW {view_database}.{view_table} TO \
             {target_database}.{target_table} AS {query_sql}"
        ),
    };

    Ok(BoundStatement {
        kind: BoundKind::CreateMaterializedView {
            info: info.clone(),
            source: format!("{source_database}.{source_table}"),
            target: format!("{target_database}.{target_table}"),
            select: Box::new(select),
            if_not_exists: create.if_not_exists,
            or_replace: create.or_replace,
        },
        table: info,
        referenced_columns: Vec::new(),
        format: None,
        namespace: namespace.to_string(),
        database: view_database,
    })
}

/// `CREATE DICTIONARY …` (`FR-CH-159`–`161`). The source, layout, key,
/// attributes and lifetime are validated here; an unsupported source or layout
/// is refused by its own name. Every property is stored on the descriptor, so
/// the executor loads exactly what was validated.
fn bind_create_dictionary<R: TableResolver>(
    create: &CreateDictionary,
    resolver: &R,
    namespace: &str,
    database: &str,
) -> Result<BoundStatement, ClickHouseError> {
    let target_database = create.name.database().unwrap_or(database).to_string();
    let name = create.name.table().to_string();
    let span = create.span;

    // `FR-CH-160`: only a product table is a supported source. Every other
    // source name is refused by name, never opened.
    let source_name = create.source.source.to_ascii_lowercase();
    if source_name != "clickhouse" {
        return Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            format!(
                "Dictionary source {} is not implemented: only CLICKHOUSE(TABLE ...) is supported",
                create.source.source
            ),
            create.source.span,
        ));
    }
    let Some(source_table) = create.source.table.as_deref() else {
        return Err(ClickHouseError::at(
            BAD_ARGUMENTS,
            "CLICKHOUSE dictionary source requires TABLE '<name>'",
            create.source.span,
        ));
    };
    let (source_database, source_table) = match source_table.split_once('.') {
        Some((database, table)) => (database.to_string(), table.to_string()),
        None => (
            create
                .source
                .database
                .clone()
                .unwrap_or_else(|| target_database.clone()),
            source_table.to_string(),
        ),
    };
    if source_database.is_empty() || source_table.is_empty() {
        return Err(ClickHouseError::at(
            BAD_ARGUMENTS,
            "CLICKHOUSE dictionary source names an empty table",
            create.source.span,
        ));
    }
    let source = resolver.resolve(&source_database, &source_table)?;
    if source_database != target_database {
        return Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            format!(
                "Dictionary source {source_database}.{source_table} is outside database {target_database}"
            ),
            create.source.span,
        ));
    }
    if spacestorage_query::columnar_ir::is_virtual_engine(&source.engine)
        || spacestorage_query::columnar_ir::is_dictionary_engine(&source.engine)
    {
        return Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            format!(
                "Dictionary source {}.{} is a {}",
                source.database, source.name, source.engine
            ),
            create.source.span,
        ));
    }
    authorize_source_read(
        &MultiEnv {
            resolver,
            namespace,
            database,
            ctes: &BTreeMap::new(),
            view_depth: 0,
            view_stack: Vec::new(),
            read_as: None,
        },
        &source.database,
        &source.name,
    )?;

    // `FR-CH-161`: a layout the build does not implement is refused by name,
    // never accepted and then treated as another layout.
    let Some(layout) =
        spacestorage_query::dictionary::DictionaryLayout::parse(&create.layout.layout)
    else {
        return Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            format!(
                "Dictionary layout {} is not implemented: only FLAT() is supported",
                create.layout.layout
            ),
            create.layout.span,
        ));
    };

    if create.columns.is_empty() {
        return Err(ClickHouseError::at(
            BAD_ARGUMENTS,
            "DICTIONARY declares no columns",
            span,
        ));
    }
    let key_name = create.primary_key.name.clone();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut columns = Vec::with_capacity(create.columns.len());
    let mut attributes = Vec::new();
    let mut key_domain = None;
    let mut key_default_declared = false;
    for (ordinal, column) in create.columns.iter().enumerate() {
        let lower = column.name.name.to_ascii_lowercase();
        if !seen.insert(lower) {
            return Err(ClickHouseError::at(
                BAD_ARGUMENTS,
                format!("DICTIONARY column {} is declared twice", column.name.name),
                column.span,
            ));
        }
        let domain = domain_for_type(column.ty.clone());
        if domain.is_composite() || domain.is_nullable() {
            return Err(ClickHouseError::at(
                NOT_IMPLEMENTED,
                format!(
                    "DICTIONARY column {} has type {}; only non-nullable scalar attributes are supported",
                    column.name.name,
                    domain.report_name()
                ),
                column.span,
            ));
        }
        if let Some(literal) = &column.default {
            let raw = default_literal(literal, column.span)?;
            coerce_value(raw, domain.clone(), column.span)?;
        }
        let is_key = column.name.name.eq_ignore_ascii_case(&key_name);
        if is_key {
            if key_domain.is_some() {
                return Err(ClickHouseError::at(
                    BAD_ARGUMENTS,
                    "DICTIONARY declares more than one primary key column",
                    column.span,
                ));
            }
            if column.default.is_some() {
                key_default_declared = true;
            }
            key_domain = Some(domain.clone());
        } else {
            attributes.push(spacestorage_query::dictionary::DictionaryAttribute {
                name: column.name.name.clone(),
                domain: domain.clone(),
                default: match &column.default {
                    Some(literal) => {
                        let raw = default_literal(literal, column.span)?;
                        Some(coerce_value(raw, domain.clone(), column.span)?)
                    }
                    None => None,
                },
                hierarchical: column.hierarchical,
                injective: column.injective,
            });
        }
        columns.push(ColumnDef {
            name: column.name.name.clone(),
            ordinal: u16::try_from(ordinal)
                .map_err(|_| ClickHouseError::bad_arguments("too many dictionary columns", span))?,
            domain,
            nullable: false,
            default: None,
            comment: None,
            codec: None,
        });
    }
    let Some(key_domain) = key_domain else {
        return Err(ClickHouseError::at(
            BAD_ARGUMENTS,
            format!("DICTIONARY primary key column {key_name} is not declared"),
            span,
        ));
    };
    if key_default_declared {
        return Err(ClickHouseError::at(
            BAD_ARGUMENTS,
            "a DICTIONARY primary key column cannot declare DEFAULT",
            span,
        ));
    }
    if !matches!(
        key_domain,
        ValueDomain::Uint8
            | ValueDomain::Uint16
            | ValueDomain::Uint32
            | ValueDomain::Uint64
            | ValueDomain::Int8
            | ValueDomain::Int16
            | ValueDomain::Int32
            | ValueDomain::Int64
            | ValueDomain::Utf8
            | ValueDomain::FixedString { .. }
            | ValueDomain::Date
    ) {
        return Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            format!(
                "DICTIONARY key type {} is not implemented for FLAT()",
                key_domain.report_name()
            ),
            span,
        ));
    }

    // Every declared attribute must exist in the source with a compatible type;
    // a dictionary that silently defaulted a missing column would serve data
    // that is not in the source.
    if !source
        .columns
        .iter()
        .any(|column| column.name.eq_ignore_ascii_case(&key_name))
    {
        return Err(ClickHouseError::at(
            BAD_ARGUMENTS,
            format!(
                "Dictionary key column {key_name} is not in source {}.{}",
                source.database, source.name
            ),
            span,
        ));
    }
    for attribute in &attributes {
        let Some(source_column) = source
            .columns
            .iter()
            .find(|column| column.name.eq_ignore_ascii_case(&attribute.name))
        else {
            return Err(ClickHouseError::at(
                BAD_ARGUMENTS,
                format!(
                    "Dictionary attribute {} is not in source {}.{}",
                    attribute.name, source.database, source.name
                ),
                span,
            ));
        };
        if !domain_compatible(&attribute.domain, &source_column.domain) {
            return Err(ClickHouseError::at(
                TYPE_MISMATCH,
                format!(
                    "Dictionary attribute {} is {} but source column {} is {}",
                    attribute.name,
                    attribute.domain.report_name(),
                    source_column.name,
                    source_column.domain.report_name()
                ),
                span,
            ));
        }
    }
    let hierarchical = attributes.iter().filter(|attribute| attribute.hierarchical).count();
    if hierarchical > 1 {
        return Err(ClickHouseError::at(
            BAD_ARGUMENTS,
            "DICTIONARY declares more than one HIERARCHICAL attribute",
            span,
        ));
    }

    let definition = spacestorage_query::dictionary::DictionaryDefinition {
        source: spacestorage_query::dictionary::DictionarySource {
            database: source.database.clone(),
            table: source.name.clone(),
        },
        layout,
        primary_key: key_name.clone(),
        key_domain: key_domain.clone(),
        attributes,
        lifetime: spacestorage_query::dictionary::DictionaryLifetime {
            min_seconds: create.lifetime.min_seconds,
            max_seconds: create.lifetime.max_seconds,
        },
    };

    let mut info = ColumnarTableInfo {
        table_id: uuid::Uuid::nil(),
        namespace: namespace.to_string(),
        database: target_database.clone(),
        name: name.clone(),
        engine: spacestorage_query::dictionary::DICTIONARY_ENGINE.into(),
        columns,
        order_by: Vec::new(),
        primary_key: vec![key_name.clone()],
        partition_by: PartitionSpec::None,
        schema_version: 1,
        index_granularity: 8192,
        settings: BTreeMap::new(),
        create_query: format!(
            "CREATE DICTIONARY {target_database}.{name} PRIMARY KEY {key_name} \
             SOURCE(CLICKHOUSE(TABLE '{}.{}')) LAYOUT(FLAT()) LIFETIME(MIN {} MAX {})",
            source.database,
            source.name,
            create.lifetime.min_seconds,
            create.lifetime.max_seconds
        ),
        sample_by: None,
        source: TableSource::User {
            database: target_database.clone(),
            table: name.clone(),
        },
    };
    info.set_dictionary_definition(&definition)
        .map_err(|error| ClickHouseError::bad_arguments(error.to_string(), span))?;
    info.set_dictionary_status(&spacestorage_query::dictionary::DictionaryStatus::default())
        .map_err(|error| ClickHouseError::bad_arguments(error.to_string(), span))?;

    Ok(BoundStatement {
        kind: BoundKind::CreateDictionary {
            info: info.clone(),
            if_not_exists: create.if_not_exists,
        },
        table: info,
        referenced_columns: Vec::new(),
        format: None,
        namespace: namespace.to_string(),
        database: target_database,
    })
}

/// `SYSTEM RELOAD DICTIONARY db.name` (`FR-CH-159/163`).
fn bind_reload_dictionary<R: TableResolver>(
    reload: &ReloadDictionary,
    resolver: &R,
    namespace: &str,
    database: &str,
) -> Result<BoundStatement, ClickHouseError> {
    let target_database = reload.name.database().unwrap_or(database).to_string();
    let table = reload.name.table().to_string();
    let info = resolver.resolve_dictionary(&target_database, &table)?;
    if info.namespace != namespace {
        return Err(ClickHouseError::new(
            crate::refusal::ACCESS_DENIED,
            format!("access to dictionary {target_database}.{table} is denied"),
        ));
    }
    resolver.authorize_read_as(
        resolver.principal(),
        &info.database,
        &info.name,
        true,
    )?;
    Ok(BoundStatement {
        kind: BoundKind::ReloadDictionary {
            database: target_database.clone(),
            table: table.clone(),
        },
        table: info,
        referenced_columns: Vec::new(),
        format: None,
        namespace: namespace.to_string(),
        database: target_database,
    })
}

fn bind_create_index<R: TableResolver>(
    create: &CreateIndex,
    resolver: &R,
    namespace: &str,
    database: &str,
) -> Result<BoundStatement, ClickHouseError> {
    let target_database = create
        .table
        .database()
        .unwrap_or(database)
        .to_string();
    let table = resolver.resolve(&target_database, create.table.table())?;
    if !is_merge_tree_family(&table.engine) {
        return Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            format!(
                "CREATE INDEX is not supported for engine {}",
                table.engine
            ),
            create.span,
        ));
    }
    let column = table
        .columns
        .iter()
        .find(|column| column.name.eq_ignore_ascii_case(&create.column.name))
        .ok_or_else(|| {
            ClickHouseError::unknown_identifier(
                &format!(
                    "{} in indexed table {}.{}",
                    create.column.name, table.database, table.name
                ),
                create.column.span,
            )
        })?;
    Ok(BoundStatement {
        kind: BoundKind::CreateIndex {
            table: table.clone(),
            name: create.name.name.clone(),
            column: column.ordinal,
            index_type: create.index_type.clone(),
            granularity: create.granularity,
            if_not_exists: create.if_not_exists,
        },
        table,
        referenced_columns: Vec::new(),
        format: None,
        namespace: namespace.to_string(),
        database: target_database,
    })
}

fn output_columns(
    schema: &[spacestorage_query::capability::ColumnMeta],
    span: Span,
) -> Result<Vec<ColumnDef>, ClickHouseError> {    if schema.is_empty() {
        return Err(ClickHouseError::bad_arguments(
            "a view needs at least one output column",
            span,
        ));
    }
    Ok(schema
        .iter()
        .enumerate()
        .map(|(position, meta)| ColumnDef {
            name: meta.name.clone(),
            ordinal: position as u16,
            domain: meta.domain.clone(),
            nullable: meta.nullable,
            default: None,
            comment: None,
            codec: None,
        })
        .collect())
}

fn view_create_text(
    database: &str,
    table: &str,
    or_replace: bool,
    if_not_exists: bool,
    security: &spacestorage_query::columnar_ir::ViewSecurity,
    query: &str,
) -> String {
    let mut text = String::from("CREATE ");
    if or_replace {
        text.push_str("OR REPLACE ");
    }
    text.push_str(&format!("VIEW {database}.{table}"));
    if if_not_exists {
        text.push_str(" IF NOT EXISTS");
    }
    match security {
        spacestorage_query::columnar_ir::ViewSecurity::Invoker => {
            text.push_str(" SQL SECURITY INVOKER");
        }
        spacestorage_query::columnar_ir::ViewSecurity::Definer(principal) => {
            text.push_str(&format!(" DEFINER = {principal} SQL SECURITY DEFINER"));
        }
    }
    text.push_str(" AS ");
    text.push_str(query);
    text
}

fn domain_compatible(
    target: &spacestorage_types::ValueDomain,
    source: &spacestorage_types::ValueDomain,
) -> bool {
    target == source
        || matches!(
            target,
            spacestorage_types::ValueDomain::SimpleAggregateFunction { arg, .. } if **arg == *source
        )
}

/// `DROP VIEW`/`DROP DICTIONARY` (and `RENAME`) require the matching live engine.
/// `DROP TABLE`/`RENAME TABLE` accept any catalog entry, exactly like ClickHouse
/// (a view is a table too).
fn validate_object_kind(
    statement: &str,
    object: DropObject,
    info: &ColumnarTableInfo,
) -> Result<(), ClickHouseError> {
    let (keyword, expected, matches) = match object {
        DropObject::Table => return Ok(()),
        DropObject::View => (
            "VIEW",
            "view",
            spacestorage_query::columnar_ir::is_virtual_engine(&info.engine),
        ),
        DropObject::Dictionary => (
            "DICTIONARY",
            "dictionary",
            spacestorage_query::columnar_ir::is_dictionary_engine(&info.engine),
        ),
    };
    if matches {
        return Ok(());
    }
    Err(ClickHouseError::new(
        NOT_IMPLEMENTED,
        format!(
            "{statement} {keyword} {}.{} is refused: it is a {}, not a {expected}",
            info.database, info.name, info.engine
        ),
    ))
}

fn validate_drop_object(
    object: DropObject,
    info: &ColumnarTableInfo,
) -> Result<(), ClickHouseError> {
    validate_object_kind("DROP", object, info)
}

fn bind_drop(
    drop: &DropTable,
    descriptor: &ColumnarTableInfo,
    namespace: &str,
    database: &str,
) -> Result<BoundStatement, ClickHouseError> {
    check_table_name(&drop.name, descriptor)?;
    let database = drop.name.database().unwrap_or(database).to_string();
    let table = drop.name.table().to_string();
    Ok(BoundStatement {
        kind: BoundKind::DropTable {
            database: database.clone(),
            table,
            if_exists: drop.if_exists,
        },
        table: descriptor.clone(),
        referenced_columns: Vec::new(),
        format: None,
        namespace: namespace.to_string(),
        database: drop.name.database().unwrap_or(&database).to_string(),
    })
}

/// `TRUNCATE TABLE [IF EXISTS] t` (`FR-CH-016`).
fn bind_truncate(
    truncate: &TruncateTable,
    descriptor: &ColumnarTableInfo,
    namespace: &str,
    database: &str,
) -> Result<BoundStatement, ClickHouseError> {
    check_table_name(&truncate.name, descriptor)?;
    if spacestorage_query::columnar_ir::is_virtual_engine(&descriptor.engine) {
        return Err(ClickHouseError::new(
            NOT_IMPLEMENTED,
            format!(
                "TRUNCATE of {} {} is not supported",
                descriptor.engine, descriptor.name
            ),
        ));
    }
    let database = truncate.name.database().unwrap_or(database).to_string();
    let table = truncate.name.table().to_string();
    Ok(BoundStatement {
        kind: BoundKind::TruncateTable {
            database: database.clone(),
            table,
            if_exists: truncate.if_exists,
        },
        table: descriptor.clone(),
        referenced_columns: Vec::new(),
        format: None,
        namespace: namespace.to_string(),
        database,
    })
}

/// Validate one projection body against the table it is declared on and turn it
/// into the durable [`columnar_ir::ProjectionDef`] (`025` W5 `T200`,
/// `FR-CH-084`).
///
/// Only a *normal* projection is accepted: a plain `SELECT <columns> [ORDER BY
/// <columns>]` over this table, with no `FROM`, joins, grouping, aggregation or
/// expression. Anything else would have to be stored as aggregate/expression
/// state the read path does not merge, so it is refused by name rather than
/// declared and silently ignored.
fn bind_projection_def(
    name: &Ident,
    query: &Select,
    table: &ColumnarTableInfo,
    span: Span,
) -> Result<columnar_ir::ProjectionDef, ClickHouseError> {
    let unsupported = |what: &str| {
        ClickHouseError::at(
            NOT_IMPLEMENTED,
            format!(
                "PROJECTION {} is not implemented for {what}; only SELECT <plain columns> [ORDER BY <plain columns>] is supported",
                name.name
            ),
            span,
        )
    };

    if !matches!(query.from, FromSource::None)
        || !query.joins.is_empty()
        || !query.ctes.is_empty()
        || !query.set_ops.is_empty()
        || query.distinct
        || query.array_join.is_some()
        || query.prewhere.is_some()
        || query.filter.is_some()
        || !query.group_by.is_empty()
        || query.group_all
        || !matches!(query.group_sets, GroupSet::None)
        || query.with_totals
        || query.having.is_some()
        || query.limit.is_some()
        || query.offset.is_some()
        || !query.settings.is_empty()
        || query.format.is_some()
    {
        return Err(unsupported("its query shape"));
    }

    let mut columns = Vec::new();
    let mut seen = BTreeSet::new();
    for item in &query.projection {
        let column = match item {
            SelectItem::Column { name: column, .. } => column,
            _ => return Err(unsupported("a non-column projection item")),
        };
        let resolved = find_column(table, &column.name)
            .ok_or_else(|| ClickHouseError::unknown_identifier(&column.name, column.span))?;
        if !seen.insert(resolved.ordinal) {
            return Err(ClickHouseError::bad_arguments(
                format!("duplicate column {} in projection {}", resolved.name, name.name),
                column.span,
            ));
        }
        columns.push(resolved.ordinal);
    }
    if columns.is_empty() {
        return Err(ClickHouseError::syntax(
            "a projection needs at least one column",
            span,
        ));
    }

    let mut order_by = Vec::new();
    for item in &query.order_by {
        let expr = match &item.expr {
            Expr::Column(column) => column,
            _ => return Err(unsupported("a non-column ORDER BY expression")),
        };
        let resolved = projection_column(table, expr)
            .ok_or_else(|| ClickHouseError::unknown_identifier(expr.table(), expr.span))?;
        if !columns.contains(&resolved.ordinal) {
            return Err(ClickHouseError::bad_arguments(
                format!(
                    "ORDER BY column {} must also be selected by projection {}",
                    resolved.name, name.name
                ),
                item.span,
            ));
        }
        if !order_by.contains(&resolved.ordinal) {
            order_by.push(resolved.ordinal);
        }
    }

    Ok(columnar_ir::ProjectionDef {
        name: name.name.clone(),
        query: crate::render::select_sql(query),
        columns,
        order_by,
        kind: columnar_ir::ProjectionKind::Normal,
    })
}

/// Resolve a projection column name. A qualified name is only accepted when it
/// names this table; any other qualifier would read a table the projection body
/// is not allowed to touch.
fn projection_column<'a>(
    table: &'a ColumnarTableInfo,
    name: &QualifiedName,
) -> Option<&'a ColumnDef> {
    if let Some(database) = name.database() {
        if !database.eq_ignore_ascii_case(&table.database) {
            return None;
        }
    }
    if name.parts.len() > 1 && !name.table().eq_ignore_ascii_case(&table.name) {
        return None;
    }
    find_column(table, name.table())
}

/// `ALTER TABLE … UPDATE|DELETE|MATERIALIZE TTL` (`FR-CH-080/081/082`).
fn bind_alter(
    alter: &AlterTable,
    descriptor: &ColumnarTableInfo,
    namespace: &str,
    database: &str,
) -> Result<BoundStatement, ClickHouseError> {
    bind_alter_with(
        alter,
        descriptor,
        namespace,
        database,
        &SingleTable(descriptor),
    )
}

fn bind_alter_with<R: TableResolver>(
    alter: &AlterTable,
    descriptor: &ColumnarTableInfo,
    namespace: &str,
    database: &str,
    resolver: &R,
) -> Result<BoundStatement, ClickHouseError> {
    check_table_name(&alter.name, descriptor)?;
    let database = alter.name.database().unwrap_or(database).to_string();
    let table = alter.name.table().to_string();

    // A mutation rewrites stored parts through the merge machinery; the plain
    // log/special engines have no parts to mutate.
    if !is_merge_tree_family(&descriptor.engine) {
        return Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            format!(
                "ALTER TABLE is not supported for engine {}",
                descriptor.engine
            ),
            alter.span,
        ));
    }
    if descriptor.ttl_clauses().is_empty()
        && alter
            .commands
            .iter()
            .any(|command| matches!(command, AlterCommand::MaterializeTtl { .. }))
    {
        return Err(ClickHouseError::bad_arguments(
            format!("table {table} has no TTL to materialize"),
            alter.span,
        ));
    }

    // A table with no `PARTITION BY` has no partition to name. ClickHouse
    // refuses a partition command there; resolving the selector as the empty
    // partition id would address every part and silently drop the table's
    // contents (`T264`, `FR-CH-085`).
    if matches!(descriptor.partition_by, PartitionSpec::None) {
        let partition_selector = alter.commands.iter().find_map(|command| match command {
            AlterCommand::MovePartition { span, .. }
            | AlterCommand::DetachPartition { span, .. }
            | AlterCommand::DropPartition { span, .. }
            | AlterCommand::AttachPartition { span, .. }
            | AlterCommand::ReplacePartition { span, .. }
            | AlterCommand::FetchPartition { span, .. } => Some(*span),
            AlterCommand::Update {
                partition: Some(_),
                span,
                ..
            }
            | AlterCommand::Delete {
                partition: Some(_),
                span,
                ..
            } => Some(*span),
            _ => None,
        });
        if let Some(span) = partition_selector {
            return Err(ClickHouseError::bad_arguments(
                format!("table {table} is not partitioned: PARTITION BY is absent"),
                span,
            ));
        }
    }

    let mut referenced = BTreeSet::new();
    let mut commands = Vec::new();
    for command in &alter.commands {
        match command {
            AlterCommand::Update {
                assignments,
                partition,
                predicate,
                ..
            } => {
                if assignments.is_empty() {
                    return Err(ClickHouseError::syntax(
                        "ALTER UPDATE needs at least one assignment",
                        alter.span,
                    ));
                }
                let mut bound_assignments = Vec::new();
                for assignment in assignments {
                    let column = find_column(descriptor, &assignment.column.name)
                        .ok_or_else(|| {
                            ClickHouseError::unknown_identifier(
                                &assignment.column.name,
                                assignment.column.span,
                            )
                        })?;
                    let value = bind_expr(&assignment.expr, descriptor)?;
                    let value = coerce(value, column.domain.clone(), assignment.span)?;
                    collect_columns(&value, &mut referenced);
                    bound_assignments.push((column.ordinal, value));
                }
                let predicate = match predicate {
                    Some(predicate) => {
                        let bound = bind_expr(predicate, descriptor)?;
                        collect_columns(&bound, &mut referenced);
                        Some(bound)
                    }
                    None => None,
                };
                commands.push(BoundAlterCommand::Update {
                    assignments: bound_assignments,
                    partition: partition.as_ref().map(literal_text),
                    predicate,
                });
            }
            AlterCommand::Delete {
                partition,
                predicate,
                ..
            } => {
                let bound = bind_expr(predicate, descriptor)?;
                collect_columns(&bound, &mut referenced);
                commands.push(BoundAlterCommand::Delete {
                    partition: partition.as_ref().map(literal_text),
                    predicate: bound,
                });
            }
            AlterCommand::MaterializeTtl { .. } => {
                commands.push(BoundAlterCommand::MaterializeTtl);
            }
            AlterCommand::MovePartition {
                partition,
                destination,
                span,
            } => {
                let partition = bound_partition(partition, *span)?;
                let destination = match destination {
                    PartitionDestination::Table(name) => {
                        let target_database = name.database().unwrap_or(database.as_str());
                        let target = resolver.resolve(target_database, name.table())?;
                        if target.table_id == descriptor.table_id {
                            return Err(ClickHouseError::bad_arguments(
                                "MOVE PARTITION needs a different destination table",
                                *span,
                            ));
                        }
                        BoundPartitionDestination::Table(target)
                    }
                    PartitionDestination::Disk(_) | PartitionDestination::Volume(_) => {
                        return Err(ClickHouseError::at(
                            NOT_IMPLEMENTED,
                            "MOVE PARTITION TO DISK or VOLUME is not implemented",
                            *span,
                        ))
                    }
                };
                commands.push(BoundAlterCommand::MovePartition {
                    partition,
                    destination,
                });
            }
            AlterCommand::DetachPartition { partition, span } => {
                commands.push(BoundAlterCommand::DetachPartition {
                    partition: bound_partition(partition, *span)?,
                });
            }
            AlterCommand::DropPartition { partition, span } => {
                commands.push(BoundAlterCommand::DropPartition {
                    partition: bound_partition(partition, *span)?,
                });
            }
            AlterCommand::AttachPartition { partition, span } => {
                commands.push(BoundAlterCommand::AttachPartition {
                    partition: bound_partition(partition, *span)?,
                });
            }
            AlterCommand::ReplacePartition {
                partition,
                source,
                span,
            } => {
                let partition = bound_partition(partition, *span)?;
                let source_database = source.database().unwrap_or(database.as_str());
                let source = resolver.resolve(source_database, source.table())?;
                if source.table_id == descriptor.table_id {
                    return Err(ClickHouseError::bad_arguments(
                        "REPLACE PARTITION needs a different source table",
                        *span,
                    ));
                }
                commands.push(BoundAlterCommand::ReplacePartition { partition, source });
            }
            AlterCommand::FetchPartition {
                partition,
                source,
                span,
            } => {
                let partition = bound_partition(partition, *span)?;
                let source_database = source.database().unwrap_or(database.as_str());
                let source = resolver.resolve(source_database, source.table())?;
                if source.table_id == descriptor.table_id {
                    return Err(ClickHouseError::bad_arguments(
                        "FETCH PARTITION needs a different source table",
                        *span,
                    ));
                }
                commands.push(BoundAlterCommand::FetchPartition { partition, source });
            }
            AlterCommand::ModifyColumn {
                column,
                ty,
                codec,
                span,
            } => {
                let existing = find_column(descriptor, &column.name)
                    .ok_or_else(|| {
                        ClickHouseError::unknown_identifier(&column.name, column.span)
                    })?;
                let from = existing.domain.clone();
                let to = domain_for_type(ty.clone());
                let codec_to = match codec {
                    Some(spec) => resolve_codec(Some(spec), &to)?,
                    // No CODEC in the statement keeps the declared chain; an
                    // empty chain is still normalized as `NONE`.
                    None => existing.codec.clone(),
                };
                if from == to && existing.codec == codec_to {
                    // Same declared type and codec: a no-op, exactly like
                    // ClickHouse.
                    continue;
                }
                if from != to && !spacestorage_query::coerce::modify_compatible(&from, &to) {
                    return Err(ClickHouseError::at(
                        TYPE_MISMATCH,
                        format!(
                            "cannot convert column {} from {} to {}: no documented conversion",
                            column.name,
                            from.clickhouse_type_name(),
                            to.clickhouse_type_name()
                        ),
                        *span,
                    ));
                }
                commands.push(BoundAlterCommand::ModifyColumn {
                    column: existing.ordinal,
                    from,
                    to,
                    codec_from: existing.codec.clone(),
                    codec_to,
                });
            }
            AlterCommand::Projection {
                action,
                name,
                query,
                span,
            } => {
                // A projection only exists on a MergeTree-family table: every
                // other engine stores one flat file, so a per-part projection has
                // nowhere to live. Refuse by name instead of declaring it.
                if !is_merge_tree_family(&descriptor.engine) {
                    return Err(ClickHouseError::at(
                        NOT_IMPLEMENTED,
                        format!(
                            "PROJECTION is not implemented on engine {}",
                            descriptor.engine
                        ),
                        *span,
                    ));
                }
                let def = match (action, query) {
                    (crate::ast::ProjectionAction::Add, Some(query)) => {
                        Some(bind_projection_def(name, query, descriptor, *span)?)
                    }
                    (crate::ast::ProjectionAction::Add, None) => {
                        return Err(ClickHouseError::syntax(
                            "ADD PROJECTION needs a query body",
                            *span,
                        ))
                    }
                    (_, None) => None,
                    (_, Some(_)) => {
                        return Err(ClickHouseError::syntax(
                            "only ADD PROJECTION carries a query body",
                            *span,
                        ))
                    }
                };
                commands.push(BoundAlterCommand::Projection {
                    action: *action,
                    name: name.name.clone(),
                    def,
                });
            }
        }
    }

    Ok(BoundStatement {
        kind: BoundKind::Alter {
            table: descriptor.clone(),
            commands,
        },
        table: descriptor.clone(),
        referenced_columns: referenced.into_iter().collect(),
        format: None,
        namespace: namespace.to_string(),
        database,
    })
}

/// Bind `RENAME TABLE a TO b [, c TO d]` (`FR-CH-016/249`).
///
/// The atomicity gate is the executor: it re-checks the whole target set under
/// one catalog write. Binding still resolves every source and catches a name
/// that is already taken by a table outside the renamed set, so a typo is a
/// named `60`/`57` before anything durable exists.
fn bind_rename<R: TableResolver>(
    pairs: &[RenamePair],
    object: RenameObject,
    resolver: &R,
    namespace: &str,
    database: &str,
) -> Result<BoundStatement, ClickHouseError> {
    if pairs.is_empty() {
        return Err(ClickHouseError::syntax(
            "RENAME TABLE needs at least one pair",
            crate::span::Span::new(0, 0),
        ));
    }
    let existing = resolver.list_tables()?;
    let mut bound = Vec::with_capacity(pairs.len());
    let mut sources = BTreeSet::new();
    let mut targets = BTreeSet::new();
    for pair in pairs {
        let from_database = pair.from.database().unwrap_or(database);
        let from = resolver.resolve(from_database, pair.from.table())?;
        validate_object_kind(
            "RENAME",
            match object {
                RenameObject::Table => DropObject::Table,
                RenameObject::View => DropObject::View,
                RenameObject::Dictionary => DropObject::Dictionary,
            },
            &from,
        )?;
        let to_database = pair.to.database().unwrap_or(database).to_string();
        let to_table = pair.to.table().to_string();
        if from.database == to_database && from.name == to_table {
            return Err(ClickHouseError::bad_arguments(
                format!("RENAME target {} is the source table", pair.to.table()),
                pair.span,
            ));
        }
        if !sources.insert((from.database.clone(), from.name.clone())) {
            return Err(ClickHouseError::bad_arguments(
                format!("table {} is renamed twice", pair.from.table()),
                pair.span,
            ));
        }
        if !targets.insert((to_database.clone(), to_table.clone())) {
            return Err(ClickHouseError::bad_arguments(
                format!("target name {} appears twice", pair.to.table()),
                pair.span,
            ));
        }
        bound.push(BoundRename {
            from,
            to_database,
            to_table,
        });
    }
    for rename in &bound {
        let target = (rename.to_database.clone(), rename.to_table.clone());
        // A target that another pair renames away is a legal permutation.
        if sources.contains(&target) {
            continue;
        }
        if existing
            .iter()
            .any(|table| table.database == target.0 && table.name == target.1)
        {
            return Err(ClickHouseError::at(
                TABLE_ALREADY_EXISTS,
                format!("table {} already exists", rename.to_table),
                crate::span::Span::new(0, 0),
            ));
        }
    }
    let first = bound[0].from.clone();
    Ok(BoundStatement {
        kind: BoundKind::RenameTable { pairs: bound },
        table: first,
        referenced_columns: Vec::new(),
        format: None,
        namespace: namespace.to_string(),
        database: database.to_string(),
    })
}

/// Bind `EXCHANGE TABLES a AND b` (`FR-CH-016/249`).
fn bind_exchange<R: TableResolver>(
    first: &QualifiedName,
    second: &QualifiedName,
    resolver: &R,
    namespace: &str,
    database: &str,
) -> Result<BoundStatement, ClickHouseError> {
    let first_database = first.database().unwrap_or(database);
    let second_database = second.database().unwrap_or(database);
    let second_span = second.span;
    let first = resolver.resolve(first_database, first.table())?;
    let second = resolver.resolve(second_database, second.table())?;
    if first.table_id == second.table_id {
        return Err(ClickHouseError::bad_arguments(
            "EXCHANGE TABLES needs two different tables",
            second_span,
        ));
    }
    Ok(BoundStatement {
        kind: BoundKind::ExchangeTables {
            first: first.clone(),
            second,
        },
        table: first,
        referenced_columns: Vec::new(),
        format: None,
        namespace: namespace.to_string(),
        database: database.to_string(),
    })
}

/// One `ALTER TABLE … PARTITION` selector: the raw key text plus whether
/// `PARTITION ID` bypassed key derivation.
fn bound_partition(
    partition: &PartitionSelector,
    span: crate::span::Span,
) -> Result<BoundPartitionRef, ClickHouseError> {
    let text = partition.text();
    if text.is_empty() {
        return Err(ClickHouseError::bad_arguments(
            "PARTITION needs a non-empty key",
            span,
        ));
    }
    if text.len() > 256 {
        return Err(ClickHouseError::bad_arguments(
            "PARTITION key is too long",
            span,
        ));
    }
    Ok(BoundPartitionRef {
        text,
        by_id: partition.by_id(),
    })
}

fn bind_insert(
    insert: &Insert,
    descriptor: &ColumnarTableInfo,
    namespace: &str,
    database: &str,
) -> Result<BoundStatement, ClickHouseError> {
    bind_insert_with(
        insert,
        descriptor,
        &SingleTable(descriptor),
        namespace,
        database,
    )
}

fn bind_insert_with<R: TableResolver>(
    insert: &Insert,
    descriptor: &ColumnarTableInfo,
    resolver: &R,
    namespace: &str,
    database: &str,
) -> Result<BoundStatement, ClickHouseError> {
    check_table_name(&insert.table, descriptor)?;
    if spacestorage_query::columnar_ir::is_virtual_engine(&descriptor.engine) {
        return Err(ClickHouseError::new(
            NOT_IMPLEMENTED,
            format!(
                "INSERT into {} {} is not supported",
                descriptor.engine, descriptor.name
            ),
        ));
    }

    let columns: Vec<&ColumnDef> = match &insert.columns {
        Some(names) => {
            let mut seen = BTreeSet::new();
            let mut columns = Vec::new();
            for name in names {
                if !seen.insert(name.name.clone()) {
                    return Err(ClickHouseError::bad_arguments(
                        format!("column {} is specified twice", name.name),
                        name.span,
                    ));
                }
                columns.push(
                    find_column(descriptor, &name.name)
                        .ok_or_else(|| ClickHouseError::unknown_identifier(&name.name, name.span))?,
                );
            }
            // Every omitted column must have a DEFAULT or be Nullable (its
            // implicit default is NULL) (`FR-CH-047/060`).
            for column in &descriptor.columns {
                if !seen.contains(&column.name)
                    && column.default.is_none()
                    && !column.domain.is_nullable()
                {
                    return Err(ClickHouseError::bad_arguments(
                        format!("column {} has no DEFAULT", column.name),
                        insert.span,
                    ));
                }
            }
            columns
        }
        None => descriptor.columns.iter().collect(),
    };

    let ordinals: Vec<u16> = columns.iter().map(|column| column.ordinal).collect();
    let (values, select, referenced): (
        Option<Vec<Vec<BoundExpr>>>,
        Option<Box<BoundSelect>>,
        Vec<u16>,
    ) = match &insert.source {
        InsertSource::Values(rows) => {
            let mut bound_rows = Vec::new();
            let mut referenced = BTreeSet::new();
            for row in rows {
                if row.len() != columns.len() {
                    return Err(ClickHouseError::syntax(
                        format!(
                            "VALUES row has {} values but {} columns were named",
                            row.len(),
                            columns.len()
                        ),
                        insert.span,
                    ));
                }
                let mut bound_row = Vec::new();
                for (expr, column) in row.iter().zip(&columns) {
                    let bound = bind_expr(expr, descriptor)?;
                    let bound = coerce(bound, column.domain.clone(), expr.span())?;
                    collect_columns(&bound, &mut referenced);
                    bound_row.push(bound);
                }
                bound_rows.push(bound_row);
            }
            (Some(bound_rows), None, referenced.into_iter().collect())
        }
        // `INSERT … FORMAT <name>` (`T173`): the rows arrive from the transport
        // payload and are decoded by the handler into typed values after
        // binding. Binding validates the target/column list and leaves an empty
        // row set; the format refusal happens before the payload is read.
        InsertSource::Format { .. } => (Some(Vec::new()), None, Vec::new()),
        InsertSource::Select(select) => {
            let bound = bind_select_with(select, resolver, namespace, database)?;
            let select = match bound.kind {
                BoundKind::Select(select) => select,
                _ => {
                    return Err(ClickHouseError::syntax(
                        "INSERT SELECT did not bind to a SELECT",
                        select.span,
                    ));
                }
            };
            if select.projection.len() != columns.len() {
                return Err(ClickHouseError::syntax(
                    format!(
                        "INSERT SELECT returns {} columns but {} were named",
                        select.projection.len(),
                        columns.len()
                    ),
                    insert.span,
                ));
            }
            let referenced = select.referenced_columns(descriptor);
            (None, Some(Box::new(select)), referenced)
        }
    };

    let referenced: Vec<u16> = referenced.into_iter().collect();
    Ok(BoundStatement {
        kind: BoundKind::Insert {
            columns: ordinals,
            values,
            select,
        },
        table: descriptor.clone(),
        referenced_columns: referenced,
        format: None,
        namespace: namespace.to_string(),
        database: insert.table.database().unwrap_or(database).to_string(),
    })
}

fn bind_select(
    select: &Select,
    descriptor: &ColumnarTableInfo,
    namespace: &str,
    database: &str,
) -> Result<BoundStatement, ClickHouseError> {
    // `ARRAY JOIN` needs the multi-source scope even for a single table: it
    // appends alias ordinals and rewrites the joined column's domain. A safe
    // table function in `FROM` names no catalog table, so it also takes the
    // general binder (`FR-CH-180`).
    if select.array_join.is_some()
        || matches!(select.from, FromSource::TableFunction { .. })
    {
        return bind_select_with(select, &SingleTable(descriptor), namespace, database);
    }
    let (from_name, final_state, sample) = match &select.from {
        FromSource::Table {
            name,
            final_state,
            sample,
            ..
        } => (name, *final_state, *sample),
        _ => {
            return Err(ClickHouseError::not_implemented(
                "a derived table in the single-descriptor binder",
                select.from.span(),
            ))
        }
    };
    check_table_name(from_name, descriptor)?;
    if let Some(sample) = sample {
        let key = descriptor.sample_by.as_deref().ok_or_else(|| {
            ClickHouseError::not_implemented(
                "SAMPLE on a table without SAMPLE BY",
                sample.span,
            )
        })?;
        if find_column(descriptor, key).is_none() {
            return Err(ClickHouseError::bad_arguments(
                format!("SAMPLE BY column {key} does not exist"),
                sample.span,
            ));
        }
    }

    let aggregate_mode = select.distinct
        || select.group_all
        || !select.group_by.is_empty()
        || select.having.is_some()
        || select
            .projection
            .iter()
            .any(|item| projection_contains_aggregate(item));

    let mut binder = SelectBinder {
        descriptor,
        aggregates: Vec::new(),
        group_by: Vec::new(),
        windows: Vec::new(),
    };

    // Group keys are bound before the projection: an output column is only
    // legal when it is one of them.
    if aggregate_mode {
        let group_asts = group_by_asts(select);
        for expr in &group_asts {
            let bound = binder.bind_source(expr)?;
            if !binder.group_by.contains(&bound) {
                binder.group_by.push(bound);
            }
        }
    }

    let prewhere = match &select.prewhere {
        Some(expr) => Some(bind_expr(expr, descriptor)?),
        None => None,
    };
    let filter = match &select.filter {
        Some(expr) => Some(bind_expr(expr, descriptor)?),
        None => None,
    };

    let mut projection = Vec::new();
    let mut wildcard = false;
    for item in &select.projection {
        match item {
            SelectItem::Wildcard => {
                wildcard = true;
                for column in &descriptor.columns {
                    let expr = BoundExpr::Column(column.ordinal);
                    let expr = binder.output_expr(expr)?;
                    projection.push(BoundOutput {
                        expr,
                        alias: None,
                    });
                }
            }
            SelectItem::WildcardExcept(excluded) => {
                wildcard = true;
                for column in &descriptor.columns {
                    if excluded.iter().any(|name| name.name == column.name) {
                        continue;
                    }
                    let expr = binder.output_expr(BoundExpr::Column(column.ordinal))?;
                    projection.push(BoundOutput {
                        expr,
                        alias: None,
                    });
                }
            }
            SelectItem::WildcardReplace(replacements) => {
                wildcard = true;
                for column in &descriptor.columns {
                    if let Some((expr, _)) = replacements
                        .iter()
                        .find(|(_, name)| name.name == column.name)
                    {
                        let bound = binder.bind_output_expr(expr)?;
                        projection.push(BoundOutput {
                            expr: bound,
                            alias: Some(column.name.clone()),
                        });
                    } else {
                        let expr = binder.output_expr(BoundExpr::Column(column.ordinal))?;
                        projection.push(BoundOutput {
                            expr,
                            alias: None,
                        });
                    }
                }
            }
            SelectItem::Columns(matchers) => {
                wildcard = true;
                for column in &descriptor.columns {
                    if !column_matches(&column.name, matchers)? {
                        continue;
                    }
                    let expr = binder.output_expr(BoundExpr::Column(column.ordinal))?;
                    projection.push(BoundOutput {
                        expr,
                        alias: None,
                    });
                }
            }
            SelectItem::Column { name, alias } => {
                let column = find_column(descriptor, &name.name)
                    .ok_or_else(|| ClickHouseError::unknown_identifier(&name.name, name.span))?;
                let expr = binder.output_expr(BoundExpr::Column(column.ordinal))?;
                projection.push(BoundOutput {
                    expr,
                    alias: alias.as_ref().map(|alias| alias.name.clone()),
                });
            }
            SelectItem::Expression { expr, alias } => {
                let bound = binder.bind_output_expr(expr)?;
                projection.push(BoundOutput {
                    expr: bound,
                    alias: alias.as_ref().map(|alias| alias.name.clone()),
                });
            }
        }
    }

    if !binder.windows.is_empty() && aggregate_mode {
        return Err(ClickHouseError::not_implemented(
            "a window function together with GROUP BY/aggregation",
            select.span,
        ));
    }

    // `SELECT DISTINCT` with no aggregation is a hash distinct over the
    // projected expressions: every output becomes a group key.
    if select.distinct && binder.aggregates.is_empty() {
        binder.group_by = projection
            .iter()
            .filter(|output| !contains_bound_aggregate(&output.expr))
            .map(|output| match &output.expr {
                BoundExpr::AggregateRef(_) => output.expr.clone(),
                other => other.clone(),
            })
            .collect();
        let mut deduped: Vec<BoundExpr> = Vec::new();
        for key in binder.group_by.drain(..) {
            if !deduped.contains(&key) {
                deduped.push(key);
            }
        }
        binder.group_by = deduped;
        for output in &mut projection {
            if let Some(position) = binder
                .group_by
                .iter()
                .position(|key| key == &output.expr)
            {
                output.expr = BoundExpr::GroupKey(u16::try_from(position).unwrap_or(u16::MAX));
            }
        }
    }

    let having = match &select.having {
        Some(expr) => Some(bind_having(expr, &projection, &mut binder)?),
        None => None,
    };

    let mut order = Vec::new();
    if aggregate_mode || !binder.windows.is_empty() {
        for item in &select.order_by {
            let (position, expr) =
                resolve_order_output(&item.expr, &projection, &mut binder, aggregate_mode)?;
            order.push(BoundOrder::Output {
                position,
                expr,
                descending: item.direction == Direction::Desc,
            });
        }
    } else {
        for item in &select.order_by {
            let expr = match &item.expr {
                Expr::Literal(Literal::Integer(value), span) => {
                    let position = usize::try_from(*value).unwrap_or(usize::MAX);
                    if position == 0 || position > projection.len() {
                        return Err(ClickHouseError::bad_arguments(
                            format!("ORDER BY position {value} is out of range"),
                            *span,
                        ));
                    }
                    projection[position - 1].expr.clone()
                }
                Expr::Column(name)
                    if name.parts.len() == 1
                        && projection
                            .iter()
                            .any(|output| output.alias.as_deref() == Some(name.table())) =>
                {
                    projection
                        .iter()
                        .find(|output| output.alias.as_deref() == Some(name.table()))
                        .map(|output| output.expr.clone())
                        .expect("alias was just found")
                }
                _ => binder.bind_output_expr(&item.expr)?,
            };
            order.push(BoundOrder::Source {
                expr,
                descending: item.direction == Direction::Desc,
            });
        }
    }

    if select.offset.is_some() && select.limit.is_none() {
        return Err(ClickHouseError::bad_arguments(
            "OFFSET requires LIMIT",
            select.span,
        ));
    }

    let (_, settings) = validate_settings(&select.settings, false)?;

    let output_schema =
        legacy_output_schema(&projection, &binder.group_by, &binder.aggregates, descriptor);
    let bound = BoundSelect {
        projection,
        wildcard,
        distinct: select.distinct,
        prewhere,
        filter,
        group_by: binder.group_by,
        group_sets: select.group_sets,
        with_totals: select.with_totals,
        aggregates: binder.aggregates,
        having,
        order,
        limit: select.limit,
        offset: select.offset.unwrap_or(0),
        with_ties: select.with_ties,
        settings,
        windows: binder.windows,
        final_state,
        sample: sample.map(|sample| sample.fraction),
        source: None,
        joins: Vec::new(),
        semi_joins: Vec::new(),
        array_join: None,
        set_ops: Vec::new(),
        output_schema,
        table: descriptor.clone(),
    };
    let referenced = bound.referenced_columns(descriptor);
    let format = select.format;
    Ok(BoundStatement {
        kind: BoundKind::Select(bound),
        table: descriptor.clone(),
        referenced_columns: referenced,
        format,
        namespace: namespace.to_string(),
        database: from_name.database().unwrap_or(database).to_string(),
    })
}

impl BoundSelect {
    /// The aggregate/aggregation phase is present when there is a group key, an
    /// aggregate call, `DISTINCT`, `HAVING` or rollup/cube/totals.
    pub fn is_aggregate(&self) -> bool {
        self.distinct
            || !self.group_by.is_empty()
            || !self.aggregates.is_empty()
            || self.having.is_some()
            || !matches!(self.group_sets, GroupSet::None)
            || self.with_totals
    }

    pub(crate) fn referenced_columns(&self, _descriptor: &ColumnarTableInfo) -> Vec<u16> {
        let mut set = BTreeSet::new();
        for output in &self.projection {
            collect_columns(&output.expr, &mut set);
        }
        for key in &self.group_by {
            collect_columns(key, &mut set);
        }
        for aggregate in &self.aggregates {
            for arg in &aggregate.args {
                collect_columns(arg, &mut set);
            }
        }
        if let Some(filter) = &self.prewhere {
            collect_columns(filter, &mut set);
        }
        if let Some(filter) = &self.filter {
            collect_columns(filter, &mut set);
        }
        if let Some(having) = &self.having {
            collect_columns(having, &mut set);
        }
        for window in &self.windows {
            for arg in &window.args {
                collect_columns(arg, &mut set);
            }
            for key in &window.partition_by {
                collect_columns(key, &mut set);
            }
            for (key, _) in &window.order_by {
                collect_columns(key, &mut set);
            }
        }
        for order in &self.order {
            if let BoundOrder::Source { expr, .. } = order {
                collect_columns(expr, &mut set);
            }
        }
        if let Some(key) = &_descriptor.sample_by {
            if let Some(column) = _descriptor
                .columns
                .iter()
                .find(|column| &column.name == key)
            {
                set.insert(column.ordinal);
            }
        }
        if self.final_state {
            for key in &_descriptor.order_by {
                if let Some(column) = _descriptor
                    .columns
                    .iter()
                    .find(|column| &column.name == key)
                {
                    set.insert(column.ordinal);
                }
            }
        }
        set.into_iter().collect()
    }
}

struct SelectBinder<'a> {
    descriptor: &'a ColumnarTableInfo,
    aggregates: Vec<BoundAggregate>,
    group_by: Vec<BoundExpr>,
    windows: Vec<BoundWindow>,
}

impl SelectBinder<'_> {
    /// Bind a row-level expression: no aggregate call may appear here.
    fn bind_source(&self, expr: &Expr) -> Result<BoundExpr, ClickHouseError> {
        if let Some(name) = first_aggregate_name(expr) {
            return Err(ClickHouseError::bad_arguments(
                format!("aggregate function {name} is not allowed here"),
                expr.span(),
            ));
        }
        bind_expr(expr, self.descriptor)
    }

    /// Bind one `f(...) OVER (…)` occurrence (`T149`).
    fn bind_window(
        &mut self,
        name: &Ident,
        args: &[Expr],
        distinct: bool,
        spec: &WindowSpec,
        span: crate::span::Span,
    ) -> Result<BoundExpr, ClickHouseError> {
        let function = canonical_window(&name.name).ok_or_else(|| {
            ClickHouseError::at(
                crate::refusal::UNKNOWN_FUNCTION,
                format!("unknown window function {}", name.name),
                name.span,
            )
        })?;
        if distinct {
            return Err(ClickHouseError::not_implemented(
                "DISTINCT in a window function",
                name.span,
            ));
        }
        if let Some(nested) = args.iter().find_map(first_aggregate_name) {
            return Err(ClickHouseError::bad_arguments(
                format!("aggregate function {nested} is not allowed in a window argument"),
                name.span,
            ));
        }
        let mut bound_args = Vec::with_capacity(args.len());
        for arg in args {
            bound_args.push(self.bind_source(arg)?);
        }
        let mut partition_by = Vec::with_capacity(spec.partition_by.len());
        for expr in &spec.partition_by {
            partition_by.push(self.bind_source(expr)?);
        }
        let mut order_by = Vec::with_capacity(spec.order_by.len());
        for item in &spec.order_by {
            order_by.push((
                self.bind_source(&item.expr)?,
                item.direction == Direction::Desc,
            ));
        }
        let frame = bind_window_frame(spec.frame, !spec.order_by.is_empty(), span)?;
        validate_window_arity(&function, bound_args.len(), span)?;
        let domain = window_domain(&function, &bound_args, self.descriptor);
        let position = u16::try_from(self.windows.len())
            .map_err(|_| ClickHouseError::bad_arguments("too many window calls", span))?;
        self.windows.push(BoundWindow {
            function,
            args: bound_args,
            partition_by,
            order_by,
            frame,
            domain,
        });
        Ok(BoundExpr::WindowRef(position))
    }

    /// Bind an output expression. Aggregate calls are extracted into
    /// `aggregates`; a bare column must be one of the group keys.
    fn bind_output_expr(&mut self, expr: &Expr) -> Result<BoundExpr, ClickHouseError> {
        match expr {
            Expr::Function {
                name,
                args,
                distinct,
                over: Some(spec),
                span,
                ..
            } => self.bind_window(name, args, *distinct, spec, *span),
            Expr::Function {
                name,
                params,
                args,
                distinct,
                ..
            } if is_aggregate_name(&name.name) => {
                let function = canonical_aggregate(&name.name);
                let limit = aggregate_limit(&function, params, name.span)?;
                let mut bound_args = Vec::with_capacity(args.len());
                for arg in args {
                    bound_args.push(self.bind_source(arg)?);
                }
                let argument = bound_args
                    .first()
                    .and_then(|arg| expr_domain(arg, self.descriptor));
                let spelling = aggregate_parts(&function);
                let function = validate_state_consumer(
                    spelling.as_ref(),
                    &function,
                    argument.as_ref(),
                    name.span,
                )?
                .unwrap_or(function);
                let position = u16::try_from(self.aggregates.len())
                    .map_err(|_| ClickHouseError::bad_arguments("too many aggregate calls", name.span))?;
                self.aggregates.push(BoundAggregate {
                    function,
                    args: bound_args,
                    distinct: *distinct,
                    alias: None,
                    limit,
                });
                Ok(BoundExpr::AggregateRef(position))
            }
            Expr::Function { name, args, span, .. } if is_literal_constructor(&name.name) => Ok(
                BoundExpr::Literal(literal_constructor(&name.name, args, *span)?),
            ),
            Expr::Function { name, args, span, .. }
                if name.name.eq_ignore_ascii_case("toTypeName") =>
            {
                if args.len() != 1 {
                    return Err(ClickHouseError::bad_arguments(
                        "toTypeName takes exactly one argument",
                        *span,
                    ));
                }
                let inner = self.bind_output_expr(&args[0])?;
                to_type_name(expr_domain(&inner, self.descriptor), *span)
            }
            Expr::Function { name, args, span, .. }
                if name.name.eq_ignore_ascii_case("accurateCast")
                    || name.name.eq_ignore_ascii_case("accurateCastOrNull") =>
            {
                if args.len() != 2 {
                    return Err(ClickHouseError::bad_arguments(
                        "accurateCast takes an expression and a type name",
                        *span,
                    ));
                }
                let inner = self.bind_output_expr(&args[0])?;
                let ty = cast_type_argument(&args[1], *span)?;
                let mode = if name.name.eq_ignore_ascii_case("accurateCastOrNull") {
                    CastMode::AccurateOrNull
                } else {
                    CastMode::Accurate
                };
                bind_cast(inner, ty, mode, *span)
            }
            Expr::Function { name, args, span, .. } => {
                let mut bound_args = Vec::with_capacity(args.len());
                let mut domains = Vec::with_capacity(args.len());
                for arg in args {
                    let bound = self.bind_output_expr(arg)?;
                    domains.push(expr_domain(&bound, self.descriptor));
                    bound_args.push(bound);
                }
                bind_scalar_call(&name.name, *span, bound_args, domains)
            }
            Expr::Column(name) => {
                let column = find_column(self.descriptor, name.table())
                    .ok_or_else(|| ClickHouseError::unknown_identifier(name.table(), name.span))?;
                self.output_expr(BoundExpr::Column(column.ordinal))
            }
            Expr::Literal(literal, span) => Ok(BoundExpr::Literal(default_literal(literal, *span)?)),
            Expr::Unary { op, expr, .. } => Ok(BoundExpr::Unary {
                op: *op,
                expr: Box::new(self.bind_output_expr(expr)?),
            }),
            Expr::Cast { expr, ty, mode, span } => {
                let inner = self.bind_output_expr(expr)?;
                bind_cast(inner, ty.clone(), *mode, *span)
            }
            Expr::Binary { op, left, right, span } => {
                let left = self.bind_output_expr(left)?;
                let right = self.bind_output_expr(right)?;
                let (left, right) = coerce_binary(*op, left, right, self.descriptor, *span)?;
                Ok(BoundExpr::Binary {
                    op: *op,
                    left: Box::new(left),
                    right: Box::new(right),
                })
            }
            Expr::Between {
                expr,
                low,
                high,
                negated,
                span: _,
            } => {
                let subject = self.bind_output_expr(expr)?;
                let low = self.bind_output_expr(low)?;
                let high = self.bind_output_expr(high)?;
                Ok(BoundExpr::Between {
                    expr: Box::new(subject),
                    low: Box::new(low),
                    high: Box::new(high),
                    negated: *negated,
                })
            }
            Expr::InList {
                expr,
                list,
                negated,
                ..
            } => {
                let subject = self.bind_output_expr(expr)?;
                let mut bound_list = Vec::new();
                for item in list {
                    bound_list.push(self.bind_output_expr(item)?);
                }
                Ok(BoundExpr::InList {
                    expr: Box::new(subject),
                    list: bound_list,
                    negated: *negated,
                })
            }
            Expr::Subquery(_, span) => Err(ClickHouseError::not_implemented(
                "a scalar subquery without a resolvable FROM source",
                *span,
            )),
            Expr::Exists { span, .. } => Err(ClickHouseError::not_implemented(
                "an EXISTS subquery without a resolvable FROM source",
                *span,
            )),
            Expr::InSubquery { span, .. } => Err(ClickHouseError::not_implemented(
                "an IN subquery without a resolvable FROM source",
                *span,
            )),
            Expr::Parameter { name, span, .. } => Err(ClickHouseError::at(
                BAD_ARGUMENTS,
                format!("parameter {} was not bound before name resolution", name.name),
                *span,
            )),
        }
    }

    /// Map a source-level expression to its group key, or refuse `36`.
    fn output_expr(&self, expr: BoundExpr) -> Result<BoundExpr, ClickHouseError> {
        if self.group_by.is_empty() && self.aggregates.is_empty() {
            return Ok(expr);
        }
        match self.group_by.iter().position(|key| key == &expr) {
            Some(position) => Ok(BoundExpr::GroupKey(
                u16::try_from(position).unwrap_or(u16::MAX),
            )),
            None => {
                let name = match &expr {
                    BoundExpr::Column(ordinal) => self
                        .descriptor
                        .columns
                        .iter()
                        .find(|column| column.ordinal == *ordinal)
                        .map(|column| column.name.clone())
                        .unwrap_or_else(|| format!("#{ordinal}")),
                    _ => "expression".into(),
                };
                Err(ClickHouseError::bad_arguments(
                    format!("column {name} is neither aggregated nor in GROUP BY"),
                    crate::span::Span::new(0, 0),
                ))
            }
        }
    }
}

fn projection_contains_aggregate(item: &SelectItem) -> bool {
    match item {
        SelectItem::Wildcard
        | SelectItem::WildcardExcept(_)
        | SelectItem::Columns(_)
        | SelectItem::Column { .. } => false,
        SelectItem::WildcardReplace(replacements) => replacements
            .iter()
            .any(|(expr, _)| first_aggregate_name(expr).is_some()),
        SelectItem::Expression { expr, .. } => first_aggregate_name(expr).is_some(),
    }
}

fn first_aggregate_name(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Function {
            name, args, over, ..
        } => {
            // A window call is not a `GROUP BY` aggregate: `sum(x) OVER (…)`
            // must not put the SELECT into aggregate mode (`T149`).
            if over.is_some() {
                None
            } else if is_aggregate_name(&name.name) {
                Some(&name.name)
            } else {
                args.iter().find_map(first_aggregate_name)
            }
        }
        Expr::Unary { expr, .. } => first_aggregate_name(expr),
        Expr::Cast { expr, .. } => first_aggregate_name(expr),
        Expr::Binary { left, right, .. } => {
            first_aggregate_name(left).or_else(|| first_aggregate_name(right))
        }
        Expr::Between {
            expr, low, high, ..
        } => first_aggregate_name(expr)
            .or_else(|| first_aggregate_name(low))
            .or_else(|| first_aggregate_name(high)),
        Expr::InList { expr, list, .. } => first_aggregate_name(expr)
            .or_else(|| list.iter().find_map(first_aggregate_name)),
        Expr::InSubquery { expr, .. } => first_aggregate_name(expr),
        Expr::Subquery(..) | Expr::Exists { .. } => None,
        Expr::Literal(..) | Expr::Column(_) | Expr::Parameter { .. } => None,
    }
}

/// The documented window function set (`FR-CH-179`). A name outside it is `46`.
pub fn is_window_name(name: &str) -> bool {
    canonical_window(name).is_some()
}

/// The canonical spelling of a window function, or `None` when it is not in the
/// documented set.
pub fn canonical_window(name: &str) -> Option<String> {
    let canonical = match name.to_ascii_lowercase().as_str() {
        "row_number" => "row_number",
        "rank" => "rank",
        "dense_rank" => "dense_rank",
        "percent_rank" => "percent_rank",
        "cume_dist" => "cume_dist",
        "ntile" => "ntile",
        "lag" => "lag",
        "lead" => "lead",
        "first_value" => "first_value",
        "last_value" => "last_value",
        "nth_value" => "nth_value",
        "sum" => "sum",
        "avg" => "avg",
        "count" => "count",
        "min" => "min",
        "max" => "max",
        "any" => "any",
        "anylast" => "anyLast",
        _ => return None,
    };
    Some(canonical.to_string())
}

fn validate_window_arity(
    function: &str,
    len: usize,
    span: Span,
) -> Result<(), ClickHouseError> {
    let valid = match function {
        "row_number" | "rank" | "dense_rank" | "percent_rank" | "cume_dist" => len == 0,
        "ntile" => len == 1,
        "lag" | "lead" => (1..=3).contains(&len),
        "nth_value" => len == 2,
        "count" => len <= 1,
        "first_value" | "last_value" | "sum" | "avg" | "min" | "max" | "any"
        | "anyLast" => len == 1,
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(ClickHouseError::bad_arguments(
            format!("window function {function} has the wrong number of arguments"),
            span,
        ))
    }
}

fn bind_window_frame(
    frame: Option<crate::ast::WindowFrame>,
    has_order: bool,
    span: Span,
) -> Result<BoundFrame, ClickHouseError> {
    let Some(frame) = frame else {
        return Ok(if has_order {
            BoundFrame {
                kind: FrameKind::Range,
                start: FrameBound::UnboundedPreceding,
                end: FrameBound::CurrentRow,
            }
        } else {
            BoundFrame {
                kind: FrameKind::Rows,
                start: FrameBound::UnboundedPreceding,
                end: FrameBound::UnboundedFollowing,
            }
        });
    };
    let kind = match frame.kind {
        crate::ast::WindowFrameKind::Rows => FrameKind::Rows,
        crate::ast::WindowFrameKind::Range => FrameKind::Range,
    };
    let convert = |bound: crate::ast::WindowFrameBound| match bound {
        crate::ast::WindowFrameBound::UnboundedPreceding => Ok(FrameBound::UnboundedPreceding),
        crate::ast::WindowFrameBound::Preceding(value) => Ok(FrameBound::Preceding(value)),
        crate::ast::WindowFrameBound::CurrentRow => Ok(FrameBound::CurrentRow),
        crate::ast::WindowFrameBound::Following(value) => Ok(FrameBound::Following(value)),
        crate::ast::WindowFrameBound::UnboundedFollowing => Ok(FrameBound::UnboundedFollowing),
    };
    let start = convert(frame.start)?;
    let end = convert(frame.end)?;
    if kind == FrameKind::Range
        && (matches!(start, FrameBound::Preceding(_) | FrameBound::Following(_))
            || matches!(end, FrameBound::Preceding(_) | FrameBound::Following(_)))
    {
        return Err(ClickHouseError::not_implemented(
            "a numeric RANGE frame offset",
            span,
        ));
    }
    if matches!(start, FrameBound::UnboundedFollowing)
        || matches!(end, FrameBound::UnboundedPreceding)
    {
        return Err(ClickHouseError::bad_arguments(
            "a window frame cannot start at UNBOUNDED FOLLOWING or end at UNBOUNDED PRECEDING",
            span,
        ));
    }
    Ok(BoundFrame { kind, start, end })
}

fn window_domain(
    function: &str,
    args: &[BoundExpr],
    descriptor: &ColumnarTableInfo,
) -> ValueDomain {
    match function {
        "row_number" | "rank" | "dense_rank" | "ntile" | "count" => ValueDomain::Uint64,
        "percent_rank" | "cume_dist" | "avg" => ValueDomain::Float64,
        "sum" => args
            .first()
            .and_then(|arg| expr_domain(arg, descriptor))
            .map(|domain| {
                if is_float(&domain) {
                    ValueDomain::Float64
                } else if is_unsigned(&domain) {
                    ValueDomain::Uint64
                } else {
                    ValueDomain::Int64
                }
            })
            .unwrap_or(ValueDomain::Int64),
        _ => args
            .first()
            .and_then(|arg| expr_domain(arg, descriptor))
            .unwrap_or(ValueDomain::Utf8),
    }
}

/// The aggregate function set executed by `columnar::exec::aggregate`. A name
/// outside it is `46`, never treated as data. `-State`, `-Merge` and
/// `finalizeAggregation` are the `T168` state surface.
pub fn is_aggregate_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("finalizeAggregation") || aggregate_parts(name).is_some()
}

/// One decomposed aggregate spelling (`025` T143/T168).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AggregateSpelling {
    pub base: String,
    pub array: bool,
    pub conditional: bool,
    /// `…State`: produce an aggregate state instead of the final value.
    pub state: bool,
    /// `…Merge`: consume aggregate states (or `SimpleAggregateFunction`
    /// values) and produce the final value.
    pub merge: bool,
}

/// Split an aggregate spelling into its base and combinators,
/// case-insensitively. The executor uses the same decomposition.
fn aggregate_parts(name: &str) -> Option<AggregateSpelling> {
    let lower = name.to_ascii_lowercase();
    let (without_state, state, merge) = if let Some(rest) = lower.strip_suffix("state") {
        if rest.is_empty() {
            (lower.as_str(), false, false)
        } else {
            (rest, true, false)
        }
    } else if let Some(rest) = lower.strip_suffix("merge") {
        if rest.is_empty() {
            (lower.as_str(), false, false)
        } else {
            (rest, false, true)
        }
    } else {
        (lower.as_str(), false, false)
    };
    let (without_if, conditional) = match without_state.strip_suffix("if") {
        Some(rest) if !rest.is_empty() => (rest, true),
        _ => (without_state, false),
    };
    let (base, array) = match without_if.strip_suffix("array") {
        Some(rest) if is_base_aggregate_name(rest) => (rest, true),
        _ => (without_if, false),
    };
    if !is_base_aggregate_name(base) && base != "grouparray" {
        return None;
    }
    Some(AggregateSpelling {
        base: base.to_string(),
        array,
        conditional,
        state,
        merge,
    })
}

fn is_base_aggregate_name(name: &str) -> bool {
    spacestorage_query::functions::aggregate_base(name).is_some()
}

fn canonical_base(base: &str) -> Option<&'static str> {
    spacestorage_query::functions::canonical_aggregate_base(base)
}

fn is_array_aggregate(name: &str) -> bool {
    aggregate_parts(name)
        .map(|parts| parts.array)
        .unwrap_or(false)
}

/// The canonical spelling (`sumif` → `sumIf`, `sumarrayif` → `sumArrayIf`) used
/// by the executor.
pub fn canonical_aggregate(name: &str) -> String {
    if name.eq_ignore_ascii_case("finalizeAggregation") {
        return "finalizeAggregation".to_string();
    }
    let Some(parts) = aggregate_parts(name) else {
        return name.to_string();
    };
    let Some(base) = canonical_base(&parts.base) else {
        return name.to_string();
    };
    let mut out = base.to_string();
    if parts.array {
        out.push_str("Array");
    }
    if parts.conditional {
        out.push_str("If");
    }
    if parts.state {
        out.push_str("State");
    }
    if parts.merge {
        out.push_str("Merge");
    }
    out
}

/// Validate a `-Merge`/`finalizeAggregation` input domain against the stored
/// function (`025` FR-CH-054). A non-state argument or a mismatched function is
/// a named `48`, never a silent re-interpretation.
fn validate_state_consumer(
    spelling: Option<&AggregateSpelling>,
    function: &str,
    argument: Option<&ValueDomain>,
    span: crate::span::Span,
) -> Result<Option<String>, ClickHouseError> {
    let finalize = function.eq_ignore_ascii_case("finalizeAggregation");
    if finalize {
        let Some(argument) = argument else {
            return Err(ClickHouseError::bad_arguments(
                "finalizeAggregation needs an aggregate-state argument",
                span,
            ));
        };
        let stored = match argument.base_domain() {
            ValueDomain::AggregateFunction { function, .. }
            | ValueDomain::SimpleAggregateFunction { function, .. } => function,
            other => {
                return Err(ClickHouseError::at(
                    crate::refusal::NOT_IMPLEMENTED,
                    format!(
                        "finalizeAggregation requires an AggregateFunction or SimpleAggregateFunction argument, found {}",
                        other.clickhouse_type_name()
                    ),
                    span,
                ))
            }
        };
        // `finalizeAggregation` is the stored function's `-Merge` spelling.
        return Ok(Some(format!("{stored}Merge")));
    }
    let Some(parts) = spelling else {
        return Ok(None);
    };
    if !parts.merge {
        return Ok(None);
    }
    let Some(argument) = argument else {
        return Err(ClickHouseError::bad_arguments(
            format!("{function} needs an aggregate-state argument"),
            span,
        ));
    };
    let (stored_function, kind) = match argument.base_domain() {
        ValueDomain::AggregateFunction { function, .. } => (function.as_str(), "AggregateFunction"),
        ValueDomain::SimpleAggregateFunction { function, .. } => {
            (function.as_str(), "SimpleAggregateFunction")
        }
        other => {
            return Err(ClickHouseError::at(
                crate::refusal::NOT_IMPLEMENTED,
                format!(
                    "{function} requires an AggregateFunction or SimpleAggregateFunction argument, found {}",
                    other.clickhouse_type_name()
                ),
                span,
            ))
        }
    };
    if !stored_function.eq_ignore_ascii_case(&parts.base) {
        return Err(ClickHouseError::at(
            crate::refusal::NOT_IMPLEMENTED,
            format!(
                "{function} cannot read a {kind}({stored_function}) state; the function must match"
            ),
            span,
        ));
    }
    Ok(None)
}

/// The result domain of `finalizeAggregation(state)`.
fn finalize_result_domain(argument: ValueDomain) -> ValueDomain {
    match argument.base_domain() {
        ValueDomain::AggregateFunction { function, args } => {
            let arg = args.first().cloned().unwrap_or(ValueDomain::Uint64);
            aggregate_result_domain(function, arg)
        }
        ValueDomain::SimpleAggregateFunction { function, arg } => {
            aggregate_result_domain(function, (**arg).clone())
        }
        other => other.clone(),
    }
}

/// Parse the aggregate parameter list. Only `groupArray(N)` carries a
/// parameter today; anything else is a named `36` rather than an ignored
/// argument (`T143`).
fn aggregate_limit(
    function: &str,
    params: &[Expr],
    span: crate::span::Span,
) -> Result<Option<u64>, ClickHouseError> {
    if params.is_empty() {
        return Ok(None);
    }
    if function != "groupArray" {
        return Err(ClickHouseError::bad_arguments(
            format!("aggregate function {function} does not take parameters"),
            span,
        ));
    }
    let [param] = params else {
        return Err(ClickHouseError::bad_arguments(
            "groupArray takes exactly one size parameter",
            span,
        ));
    };
    match param {
        Expr::Literal(Literal::Integer(value), _) if *value >= 0 => Ok(Some(
            u64::try_from(*value).map_err(|_| {
                ClickHouseError::bad_arguments("groupArray size is too large", span)
            })?,
        )),
        _ => Err(ClickHouseError::bad_arguments(
            "groupArray size must be a non-negative integer literal",
            span,
        )),
    }
}

/// `GROUP BY` keys as ASTs, resolving `GROUP BY ALL` and ordinals.
fn group_by_asts(select: &Select) -> Vec<Expr> {
    if select.group_all {
        let mut keys = Vec::new();
        for item in &select.projection {
            match item {
                SelectItem::Wildcard => {}
                SelectItem::WildcardExcept(_)
                | SelectItem::Columns(_)
                | SelectItem::Column { .. } => {}
                SelectItem::WildcardReplace(replacements) => {
                    for (expr, _) in replacements {
                        if first_aggregate_name(expr).is_none() {
                            keys.push(expr.clone());
                        }
                    }
                }
                SelectItem::Expression { expr, .. } => {
                    if first_aggregate_name(expr).is_none() {
                        keys.push(expr.clone());
                    }
                }
            }
        }
        return keys;
    }
    let mut keys = Vec::new();
    for expr in &select.group_by {
        if let Expr::Literal(Literal::Integer(value), span) = expr {
            let position = usize::try_from(*value).unwrap_or(usize::MAX);
            if position == 0 || position > select.projection.len() {
                continue;
            }
            if let Some(resolved) = projection_ast(&select.projection[position - 1]) {
                keys.push(resolved.clone());
                continue;
            }
            let _ = span;
        }
        keys.push(expr.clone());
    }
    keys
}

fn projection_ast(item: &SelectItem) -> Option<&Expr> {
    match item {
        SelectItem::Expression { expr, .. } => Some(expr),
        _ => None,
    }
}

fn bind_having(
    expr: &Expr,
    projection: &[BoundOutput],
    binder: &mut SelectBinder<'_>,
) -> Result<BoundExpr, ClickHouseError> {
    // A bare alias or `HAVING sum(x) > 1` both see the aggregate results.
    if let Expr::Column(name) = expr {
        if name.parts.len() == 1 {
            if let Some(output) = projection
                .iter()
                .find(|output| output.alias.as_deref() == Some(name.table()))
            {
                return Ok(output.expr.clone());
            }
        }
    }
    binder.bind_output_expr(expr)
}

/// Resolve an `ORDER BY` key against an aggregate/window output. A key that is
/// not projected is a named error for an aggregate query; a window query keeps
/// it as a hidden output (`position == u16::MAX`) that lowering appends and
/// then drops after sorting (`FR-CH-010`).
fn resolve_order_output(
    expr: &Expr,
    projection: &[BoundOutput],
    binder: &mut SelectBinder<'_>,
    aggregate_mode: bool,
) -> Result<(u16, BoundExpr), ClickHouseError> {
    if let Expr::Literal(Literal::Integer(value), span) = expr {
        let position = usize::try_from(*value).unwrap_or(usize::MAX);
        if position == 0 || position > projection.len() {
            return Err(ClickHouseError::bad_arguments(
                format!("ORDER BY position {value} is out of range"),
                *span,
            ));
        }
        let position = u16::try_from(position - 1).unwrap_or(u16::MAX);
        return Ok((position, projection[position as usize].expr.clone()));
    }
    if let Expr::Column(name) = expr {
        if name.parts.len() == 1 {
            if let Some(position) = projection
                .iter()
                .position(|output| output.alias.as_deref() == Some(name.table()))
            {
                let position = u16::try_from(position).unwrap_or(u16::MAX);
                return Ok((position, projection[position as usize].expr.clone()));
            }
        }
    }
    let bound = binder.bind_output_expr(expr)?;
    if let Some(position) = projection.iter().position(|output| output.expr == bound) {
        return Ok((u16::try_from(position).unwrap_or(u16::MAX), bound));
    }
    if aggregate_mode {
        if let Some(index) = binder.group_by.iter().position(|key| key == &bound) {
            let key = BoundExpr::GroupKey(u16::try_from(index).unwrap_or(u16::MAX));
            if let Some(position) = projection.iter().position(|output| output.expr == key) {
                return Ok((u16::try_from(position).unwrap_or(u16::MAX), key));
            }
        }
        return Err(ClickHouseError::bad_arguments(
            "ORDER BY in an aggregate query must name a projected alias, position or group key",
            expr.span(),
        ));
    }
    Ok((u16::MAX, bound))
}

/// Whether a column matches one of the `COLUMNS(...)` selectors (`FR-CH-007`).
fn column_matches(
    name: &str,
    matchers: &[ColumnMatcher],
) -> Result<bool, ClickHouseError> {
    for matcher in matchers {
        match matcher {
            ColumnMatcher::Name(ident) => {
                if ident.name == name {
                    return Ok(true);
                }
            }
            ColumnMatcher::Regex(pattern) => {
                let regex = regex::Regex::new(pattern).map_err(|error| {
                    ClickHouseError::bad_arguments(
                        format!("invalid COLUMNS regex {pattern}: {error}"),
                        crate::span::Span::new(0, 0),
                    )
                })?;
                if regex.is_match(name) {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

fn source_ordinal(expr: &BoundExpr) -> Option<u16> {
    match expr {
        BoundExpr::Column(ordinal) => Some(*ordinal),
        BoundExpr::Unary { expr, .. } => source_ordinal(expr),
        _ => None,
    }
}

fn contains_bound_aggregate(expr: &BoundExpr) -> bool {
    match expr {
        BoundExpr::AggregateRef(_) => true,
        BoundExpr::Unary { expr, .. } => contains_bound_aggregate(expr),
        BoundExpr::Cast { expr, .. } => contains_bound_aggregate(expr),
        BoundExpr::Call { args, .. } => args.iter().any(contains_bound_aggregate),
        BoundExpr::Binary { left, right, .. } => {
            contains_bound_aggregate(left) || contains_bound_aggregate(right)
        }
        BoundExpr::Between {
            expr, low, high, ..
        } => {
            contains_bound_aggregate(expr)
                || contains_bound_aggregate(low)
                || contains_bound_aggregate(high)
        }
        BoundExpr::InList { expr, list, .. } => {
            contains_bound_aggregate(expr) || list.iter().any(contains_bound_aggregate)
        }
        BoundExpr::Column(_)
        | BoundExpr::Literal(_)
        | BoundExpr::GroupKey(_)
        | BoundExpr::WindowRef(_) => false,
        BoundExpr::ScalarSubquery(_) | BoundExpr::Exists { .. } => false,
    }
}

fn bind_cast(
    inner: BoundExpr,
    ty: TypeName,
    mode: CastMode,
    span: Span,
) -> Result<BoundExpr, ClickHouseError> {
    let target = domain_for_type(ty);
    let domain = match mode {
        CastMode::AccurateOrNull => ValueDomain::wrap_nullable(target.clone()).normalize(),
        CastMode::Cast | CastMode::Accurate => target.clone(),
    };
    // A constant cast is checked during analysis so a value that does not fit is
    // the same named error ClickHouse raises, not a deferred execution failure.
    // `accurateCastOrNull` never folds its NULL here: the declared
    // `Nullable(T)` domain must survive to projection, so execution applies the
    // cast and produces the NULL.
    if let BoundExpr::Literal(value) = &inner {
        if let Err(error) = spacestorage_query::coerce::cast_value(value, &target) {
            if mode != CastMode::AccurateOrNull {
                return Err(ClickHouseError::at(error.code, error.message, span));
            }
        }
    }
    Ok(BoundExpr::Cast {
        expr: Box::new(inner),
        domain,
        mode,
    })
}

/// The `'Type'` second argument of `accurateCast` / `accurateCastOrNull`.
fn cast_type_argument(argument: &Expr, span: Span) -> Result<TypeName, ClickHouseError> {
    match argument {
        Expr::Literal(Literal::String(text), literal_span) => {
            crate::parser::types::parse_type_text(text, *literal_span)
        }
        _ => Err(ClickHouseError::bad_arguments(
            "the CAST type argument must be a string literal",
            span,
        )),
    }
}

/// `toTypeName(x)` returns the declared ClickHouse spelling as a `String`.
fn to_type_name(domain: Option<ValueDomain>, span: Span) -> Result<BoundExpr, ClickHouseError> {
    let domain = domain.ok_or_else(|| {
        ClickHouseError::bad_arguments("toTypeName needs an expression with a known type", span)
    })?;
    Ok(BoundExpr::Literal(LiteralValue::String(
        domain.clickhouse_type_name(),
    )))
}

/// A string-literal argument of `dictGet`-family call (`dict`, `attr`).
fn dictionary_string_argument(
    expr: &BoundExpr,
    canonical: &str,
    span: Span,
) -> Result<String, ClickHouseError> {
    match expr {
        BoundExpr::Literal(LiteralValue::String(text)) => Ok(text.clone()),
        _ => Err(ClickHouseError::bad_arguments(
            format!("{canonical} needs a string literal dictionary/attribute name"),
            span,
        )),
    }
}

/// Resolve one `dictGet`-family call against the live dictionary catalog
/// (`FR-CH-162/164/181`).
///
/// The result domain comes from the declared attribute, not from the argument
/// types, so a comparison or a function that consumes the result sees the real
/// type. The call is authorized for this dictionary in the caller's namespace;
/// a dictionary from another tenant is `497`, never served.
fn bind_dictionary_call<R: TableResolver>(
    canonical: &'static str,
    function: spacestorage_query::functions::DictionaryFunction,
    span: Span,
    args: Vec<BoundExpr>,
    env: &MultiEnv<'_, R>,
) -> Result<BoundExpr, ClickHouseError> {
    use spacestorage_query::functions::DictionaryFunction;
    let (min, max) = function.arity();
    if args.len() < usize::from(min) || args.len() > usize::from(max) {
        return Err(ClickHouseError::bad_arguments(
            format!("{canonical} takes {min} arguments, found {}", args.len()),
            span,
        ));
    }
    let dict_name = dictionary_string_argument(&args[0], canonical, span)?;
    let (database, table) = match dict_name.split_once('.') {
        Some((database, table)) => (database.to_string(), table.to_string()),
        None => (env.database.to_string(), dict_name),
    };
    let info = env.resolver.resolve_dictionary(&database, &table)?;
    if info.namespace != env.namespace {
        return Err(ClickHouseError::new(
            crate::refusal::ACCESS_DENIED,
            format!("access to dictionary {database}.{table} is denied"),
        ));
    }
    authorize_source_read(env, &info.database, &info.name)?;
    let Some(definition) = info.dictionary_definition() else {
        return Err(ClickHouseError::at(
            crate::refusal::NOT_IMPLEMENTED,
            format!("dictionary {database}.{table} has no stored definition"),
            span,
        ));
    };

    let mut attribute_domain = None;
    if matches!(
        function,
        DictionaryFunction::Get | DictionaryFunction::GetOrDefault
    ) {
        let attribute = dictionary_string_argument(&args[1], canonical, span)?;
        let domain = if attribute.eq_ignore_ascii_case(&definition.primary_key) {
            definition.key_domain.clone()
        } else {
            definition
                .attribute(&attribute)
                .map(|attribute| attribute.domain.clone())
                .ok_or_else(|| {
                    ClickHouseError::bad_arguments(
                        format!(
                            "dictionary {database}.{table} has no attribute {attribute}"
                        ),
                        span,
                    )
                })?
        };
        attribute_domain = Some(domain);
    }

    let key = definition.key_domain.clone();
    let hierarchy = matches!(
        function,
        DictionaryFunction::GetHierarchy | DictionaryFunction::IsIn | DictionaryFunction::GetRoot
    );
    if hierarchy && definition.hierarchy_attribute().is_none() {
        return Err(ClickHouseError::bad_arguments(
            format!(
                "{canonical} needs a HIERARCHICAL attribute, but dictionary {database}.{table} declares none"
            ),
            span,
        ));
    }

    let mut out = Vec::with_capacity(args.len());
    for (index, arg) in args.into_iter().enumerate() {
        // `FR-CH-162`: the evaluator keys the loaded snapshot by the durable
        // `table_id`, so the binder replaces the dictionary name with that id.
        // A same-named dictionary in another namespace can never be addressed.
        if index == 0 {
            out.push(BoundExpr::Literal(LiteralValue::String(
                info.table_id.to_string(),
            )));
            continue;
        }
        let domain = match (function, index) {
            (DictionaryFunction::Get, 2)
            | (DictionaryFunction::GetOrDefault, 2)
            | (DictionaryFunction::Has, 1)
            | (DictionaryFunction::GetHierarchy, 1)
            | (DictionaryFunction::GetRoot, 1)
            | (DictionaryFunction::IsIn, 1)
            | (DictionaryFunction::IsIn, 2) => Some(key.clone()),
            (DictionaryFunction::GetOrDefault, 3) => attribute_domain.clone(),
            _ => None,
        };
        out.push(match domain {
            Some(domain) => coerce(arg, domain, span)?,
            None => arg,
        });
    }

    let domain = match function {
        DictionaryFunction::Get | DictionaryFunction::GetOrDefault => {
            attribute_domain.unwrap_or_else(|| key.clone())
        }
        DictionaryFunction::Has | DictionaryFunction::IsIn => ValueDomain::Uint8,
        DictionaryFunction::GetHierarchy => ValueDomain::Array {
            depth: key.composite_depth().saturating_add(1),
            inner: Box::new(key),
        },
        DictionaryFunction::GetRoot => key,
    };

    Ok(BoundExpr::Call {
        function: canonical.to_string(),
        args: out,
        domain,
    })
}

fn bind_scalar_call(
    name: &str,
    span: crate::span::Span,
    args: Vec<BoundExpr>,
    domains: Vec<Option<ValueDomain>>,
) -> Result<BoundExpr, ClickHouseError> {
    use spacestorage_query::functions::{lookup, FunctionKind};
    // `dictGet`-family calls are dispatched through `bind_dictionary_call`
    // wherever a catalog is available. A single-descriptor bind has no
    // dictionary catalog, so it refuses by name instead of inventing a domain.
    if let Some((canonical, _)) =
        spacestorage_query::functions::DictionaryFunction::lookup(name)
    {
        return Err(ClickHouseError::at(
            crate::refusal::UNKNOWN_FUNCTION,
            format!("{canonical} needs a dictionary catalog, which this binder does not have"),
            span,
        ));
    }
    let Some(def) = lookup(name) else {
        return Err(ClickHouseError::at(
            crate::refusal::UNKNOWN_FUNCTION,
            format!("unknown function {name}"),
            span,
        ));
    };
    match def.kind {
        FunctionKind::Scalar => {}
        FunctionKind::Aggregate => {
            return Err(ClickHouseError::not_implemented(
                format!(
                    "{} is an aggregate function used outside an aggregate projection",
                    def.name
                ),
                span,
            ))
        }
        FunctionKind::TableFunction => {
            return Err(ClickHouseError::not_implemented(
                format!("{} is a table function, not a scalar expression", def.name),
                span,
            ))
        }
    }
    if let Some(message) = def.check_arity(args.len()) {
        return Err(ClickHouseError::at(BAD_ARGUMENTS, message, span));
    }
    let concrete: Vec<ValueDomain> = domains
        .iter()
        .map(|domain| domain.clone().unwrap_or(ValueDomain::Uint64))
        .collect();
    if domains.iter().all(Option::is_some) {
        if let Some(message) = def.check_args(&concrete) {
            return Err(ClickHouseError::at(TYPE_MISMATCH, message, span));
        }
        if let Some(message) = def.check_json_path(&concrete) {
            return Err(ClickHouseError::at(BAD_ARGUMENTS, message, span));
        }
    }
    let domain = def.return_domain(&concrete);
    Ok(BoundExpr::Call {
        function: def.name.to_string(),
        args,
        domain,
    })
}

fn bind_expr(expr: &Expr, descriptor: &ColumnarTableInfo) -> Result<BoundExpr, ClickHouseError> {    match expr {
        Expr::Literal(literal, span) => Ok(BoundExpr::Literal(default_literal(literal, *span)?)),
        Expr::Cast { expr, ty, mode, span } => {
            let inner = bind_expr(expr, descriptor)?;
            bind_cast(inner, ty.clone(), *mode, *span)
        }
        Expr::Parameter { name, span, .. } => Err(ClickHouseError::at(
            BAD_ARGUMENTS,
            format!("parameter {} was not bound before name resolution", name.name),
            *span,
        )),
        Expr::Column(name) => {
            let column = find_column(descriptor, name.table())
                .ok_or_else(|| ClickHouseError::unknown_identifier(name.table(), name.span))?;
            Ok(BoundExpr::Column(column.ordinal))
        }
        Expr::Unary { op, expr, .. } => Ok(BoundExpr::Unary {
            op: *op,
            expr: Box::new(bind_expr(expr, descriptor)?),
        }),
        Expr::Binary { op, left, right, span } => {
            let left = bind_expr(left, descriptor)?;
            let right = bind_expr(right, descriptor)?;
            let (left, right) = coerce_binary(*op, left, right, descriptor, *span)?;
            Ok(BoundExpr::Binary {
                op: *op,
                left: Box::new(left),
                right: Box::new(right),
            })
        }
        Expr::Between {
            expr,
            low,
            high,
            negated,
            span,
        } => {
            let subject = bind_expr(expr, descriptor)?;
            let mut low = bind_expr(low, descriptor)?;
            let mut high = bind_expr(high, descriptor)?;
            if let Some(domain) = expr_domain(&subject, descriptor) {
                low = coerce(low, domain.clone(), *span)?;
                high = coerce(high, domain.clone(), *span)?;
            }
            Ok(BoundExpr::Between {
                expr: Box::new(subject),
                low: Box::new(low),
                high: Box::new(high),
                negated: *negated,
            })
        }
        Expr::InList {
            expr,
            list,
            negated,
            span,
        } => {
            let subject = bind_expr(expr, descriptor)?;
            let domain = expr_domain(&subject, descriptor);
            let mut bound_list = Vec::new();
            for item in list {
                let mut bound = bind_expr(item, descriptor)?;
                if let Some(domain) = &domain {
                    bound = coerce(bound, domain.clone(), *span)?;
                }
                bound_list.push(bound);
            }
            Ok(BoundExpr::InList {
                expr: Box::new(subject),
                list: bound_list,
                negated: *negated,
            })
        }
        Expr::Function { name, args, span, .. }
            if name.name.eq_ignore_ascii_case("toTypeName") =>
        {
            if args.len() != 1 {
                return Err(ClickHouseError::bad_arguments(
                    "toTypeName takes exactly one argument",
                    *span,
                ));
            }
            let inner = bind_expr(&args[0], descriptor)?;
            to_type_name(expr_domain(&inner, descriptor), *span)
        }
        Expr::Function { name, args, span, .. }
            if name.name.eq_ignore_ascii_case("accurateCast")
                || name.name.eq_ignore_ascii_case("accurateCastOrNull") =>
        {
            if args.len() != 2 {
                return Err(ClickHouseError::bad_arguments(
                    "accurateCast takes an expression and a type name",
                    *span,
                ));
            }
            let inner = bind_expr(&args[0], descriptor)?;
            let ty = cast_type_argument(&args[1], *span)?;
            let mode = if name.name.eq_ignore_ascii_case("accurateCastOrNull") {
                CastMode::AccurateOrNull
            } else {
                CastMode::Accurate
            };
            bind_cast(inner, ty, mode, *span)
        }
        Expr::Function { name, args, span, .. } if is_literal_constructor(&name.name) => Ok(
            BoundExpr::Literal(literal_constructor(&name.name, args, *span)?),
        ),
        Expr::Function { name, args, span, .. } => {
            let mut bound_args = Vec::with_capacity(args.len());
            let mut domains = Vec::with_capacity(args.len());
            for arg in args {
                let bound = bind_expr(arg, descriptor)?;
                domains.push(expr_domain(&bound, descriptor));
                bound_args.push(bound);
            }
            bind_scalar_call(&name.name, *span, bound_args, domains)
        }
        Expr::Subquery(_, span) => Err(ClickHouseError::not_implemented(
            "a scalar subquery without a resolvable FROM source",
            *span,
        )),
        Expr::Exists { span, .. } => Err(ClickHouseError::not_implemented(
            "an EXISTS subquery without a resolvable FROM source",
            *span,
        )),
        Expr::InSubquery { span, .. } => Err(ClickHouseError::not_implemented(
            "an IN subquery without a resolvable FROM source",
            *span,
        )),
    }
}

fn coerce_binary(
    op: BinaryOp,
    left: BoundExpr,
    right: BoundExpr,
    descriptor: &ColumnarTableInfo,
    span: Span,
) -> Result<(BoundExpr, BoundExpr), ClickHouseError> {
    let left_domain = expr_domain(&left, descriptor);
    let right_domain = expr_domain(&right, descriptor);

    if op == BinaryOp::Div {
        if let BoundExpr::Literal(LiteralValue::Int(0) | LiteralValue::UInt(0)) = right {
            return Err(ClickHouseError::bad_arguments("division by zero", span));
        }
    }

    if op.is_comparison() {
        // A literal adopts the other side's domain even when its own domain is
        // not directly comparable: a string against a Date column is a date
        // literal, not a type error.
        if matches!(right, BoundExpr::Literal(_)) {
            if let Some(domain) = left_domain {
                let right = coerce(right, domain, span)?;
                return Ok((left, right));
            }
        }
        if matches!(left, BoundExpr::Literal(_)) {
            if let Some(domain) = right_domain {
                let left = coerce(left, domain, span)?;
                return Ok((left, right));
            }
        }
        match (left_domain, right_domain) {
            (Some(domain), Some(other)) => {
                if !comparable(&domain, &other) {
                    return Err(ClickHouseError::type_mismatch(
                        domain.report_name(),
                        other.report_name(),
                        span,
                    ));
                }
                if matches!(right, BoundExpr::Literal(_)) && expr_domain(&left, descriptor).is_some()
                {
                    let right = coerce(right, domain, span)?;
                    return Ok((left, right));
                }
                if matches!(left, BoundExpr::Literal(_)) && expr_domain(&right, descriptor).is_some()
                {
                    let left = coerce(left, other, span)?;
                    return Ok((left, right));
                }
            }
            (Some(domain), None) => {
                return Ok((left, resolve_untyped(right, domain, descriptor, span)?));
            }
            (None, Some(domain)) => {
                return Ok((resolve_untyped(left, domain, descriptor, span)?, right));
            }
            (None, None) => {}
        }
    }
    Ok((left, right))
}

fn resolve_untyped(
    expr: BoundExpr,
    domain: ValueDomain,
    descriptor: &ColumnarTableInfo,
    span: Span,
) -> Result<BoundExpr, ClickHouseError> {
    if let Some(other) = expr_domain(&expr, descriptor) {
        if !comparable(&domain, &other) {
            return Err(ClickHouseError::type_mismatch(
                domain.report_name(),
                other.report_name(),
                span,
            ));
        }
        return Ok(expr);
    }
    coerce(expr, domain, span)
}

fn expr_domain(expr: &BoundExpr, descriptor: &ColumnarTableInfo) -> Option<ValueDomain> {
    match expr {
        BoundExpr::Column(ordinal) => descriptor
            .columns
            .iter()
            .find(|column| column.ordinal == *ordinal)
            .map(|column| column.domain.clone()),
        BoundExpr::Literal(value) => Some(literal_domain(value)),
        BoundExpr::Unary { op: UnaryOp::Neg, expr } => expr_domain(expr, descriptor),
        BoundExpr::Unary { .. } => None,
        BoundExpr::Cast { domain, .. } => Some(domain.clone()),
        BoundExpr::Call { domain, .. } => Some(domain.clone()),
        BoundExpr::Binary { op, left, right } => {
            if op.is_comparison() || matches!(op, BinaryOp::And | BinaryOp::Or) {
                None
            } else {
                match (expr_domain(left, descriptor), expr_domain(right, descriptor)) {
                    (Some(left), Some(right)) => Some(wider(&left, &right)),
                    (Some(domain), None) | (None, Some(domain)) => Some(domain),
                    (None, None) => None,
                }
            }
        }
        BoundExpr::Between { .. } | BoundExpr::InList { .. } => None,
        BoundExpr::AggregateRef(_) | BoundExpr::GroupKey(_) | BoundExpr::WindowRef(_) => None,
        BoundExpr::ScalarSubquery(_) | BoundExpr::Exists { .. } => None,
    }
}

fn literal_domain(value: &LiteralValue) -> ValueDomain {
    value.domain()
}

fn wider(left: &ValueDomain, right: &ValueDomain) -> ValueDomain {
    if is_float(&left) || is_float(&right) {
        ValueDomain::Float64
    } else if is_unsigned(&left) && is_unsigned(&right) {
        ValueDomain::Uint64
    } else {
        ValueDomain::Int64
    }
}

fn is_float(domain: &ValueDomain) -> bool {
    matches!(domain, ValueDomain::Float32 | ValueDomain::Float64)
}

fn is_integer(domain: &ValueDomain) -> bool {
    matches!(
        domain,
        ValueDomain::Int8
            | ValueDomain::Int16
            | ValueDomain::Int32
            | ValueDomain::Int64
            | ValueDomain::Uint8
            | ValueDomain::Uint16
            | ValueDomain::Uint32
            | ValueDomain::Uint64
    )
}

/// The MergeTree engine family: the only engines with a sort key, stored parts,
/// merges, TTL and mutations (`FR-CH-091/092`).
fn is_merge_tree_family(engine: &str) -> bool {
    matches!(
        engine.to_ascii_lowercase().as_str(),
        "mergetree"
            | "replacingmergetree"
            | "summingmergetree"
            | "aggregatingmergetree"
            | "collapsingmergetree"
            | "versionedcollapsingmergetree"
            | "graphitemergetree"
            | "replicatedmergetree"
            | "replicatedreplacingmergetree"
            | "replicatedsummingmergetree"
            | "replicatedaggregatingmergetree"
            | "replicatedcollapsingmergetree"
            | "replicatedversionedcollapsingmergetree"
            | "replicatedgraphitemergetree"
    )
}

/// The canonical ClickHouse spelling of a built engine name. `None` means the
/// engine is outside the W2 set (the parser already refuses it by name).
fn canonical_engine(name: &str) -> Option<&'static str> {
    Some(match name.to_ascii_lowercase().as_str() {
        "mergetree" => "MergeTree",
        "replacingmergetree" => "ReplacingMergeTree",
        "summingmergetree" => "SummingMergeTree",
        "aggregatingmergetree" => "AggregatingMergeTree",
        "collapsingmergetree" => "CollapsingMergeTree",
        "versionedcollapsingmergetree" => "VersionedCollapsingMergeTree",
        "graphitemergetree" => "GraphiteMergeTree",
        "replicatedmergetree" => "ReplicatedMergeTree",
        "replicatedreplacingmergetree" => "ReplicatedReplacingMergeTree",
        "replicatedsummingmergetree" => "ReplicatedSummingMergeTree",
        "replicatedaggregatingmergetree" => "ReplicatedAggregatingMergeTree",
        "replicatedcollapsingmergetree" => "ReplicatedCollapsingMergeTree",
        "replicatedversionedcollapsingmergetree" => "ReplicatedVersionedCollapsingMergeTree",
        "replicatedgraphitemergetree" => "ReplicatedGraphiteMergeTree",
        "log" => "Log",
        "tinylog" => "TinyLog",
        "stripelog" => "StripeLog",
        "memory" => "Memory",
        "null" => "Null",
        "set" => "Set",
        "join" => "Join",
        "buffer" => "Buffer",
        "distributed" => "Distributed",
        _ => return None,
    })
}

/// Validate the engine name and its arguments against the declared columns.
/// Returns the canonical engine name.
fn validate_engine(
    create: &CreateTable,
    table: &ColumnarTableInfo,
    clusters: &dyn TableResolver,
    database: &str,
    table_name: &str,
) -> Result<&'static str, ClickHouseError> {
    let engine = canonical_engine(&create.engine.name).ok_or_else(|| {
        ClickHouseError::not_implemented(
            format!("engine {} is not implemented", create.engine.name),
            create.engine.span,
        )
    })?;
    let span = create.engine.span;
    // `ReplicatedMergeTree(path, replica, …)` (`FR-CH-104/154`): the first two
    // arguments are a replication path and a replica name, validated against
    // the live control plane, never treated as a filesystem/Keeper path. The
    // remaining arguments belong to the base engine and keep its semantics.
    let all_args = &create.engine.args;
    let mut args: &[EngineArg] = all_args;
    let replicated = spacestorage_query::distributed::replicated_base_engine(engine).is_some();
    let base_engine = if replicated {
        if all_args.len() < 2 {
            return Err(ClickHouseError::bad_arguments(
                format!("replication_path: {engine} takes a replication path and a replica name"),
                span,
            ));
        }
        let path = all_args[0]
            .as_string()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                ClickHouseError::bad_arguments(
                    format!("replication_path: {engine} replication path must be a non-empty string"),
                    span,
                )
            })?;
        let replica = all_args[1]
            .as_string()
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| {
                ClickHouseError::bad_arguments(
                    format!("replication_replica: {engine} replica name must be a non-empty string"),
                    span,
                )
            })?;
        // A path is an identifier: no traversal and no control characters.
        if !path.starts_with('/')
            || path.split('/').any(|segment| segment == "..")
            || path.chars().any(|ch| ch == '\0' || ch.is_control())
        {
            return Err(ClickHouseError::bad_arguments(
                format!("replication_path: {engine} replication path {path} is malformed"),
                span,
            ));
        }
        args = &all_args[2..];
        spacestorage_query::distributed::replicated_base_engine(engine)
            .expect("replicated name has a base engine")
    } else {
        engine
    };
    let require_no_args = || -> Result<(), ClickHouseError> {
        if args.is_empty() {
            Ok(())
        } else {
            Err(ClickHouseError::bad_arguments(
                format!("engine {engine} takes no arguments"),
                span,
            ))
        }
    };
    let require_column = |arg: &EngineArg| -> Result<&ColumnDef, ClickHouseError> {
        let name = arg.as_ident().ok_or_else(|| {
            ClickHouseError::bad_arguments(
                format!("engine {engine} argument must name a column"),
                span,
            )
        })?;
        find_column(table, name).ok_or_else(|| ClickHouseError::unknown_identifier(name, span))
    };
    match base_engine {
        "MergeTree" | "AggregatingMergeTree" | "Log" | "TinyLog" | "StripeLog" | "Memory"
        | "Null" | "Set" => require_no_args()?,
        "ReplacingMergeTree" => {
            if args.len() > 2 {
                return Err(ClickHouseError::bad_arguments(
                    "ReplacingMergeTree takes at most a version and an is_deleted column",
                    span,
                ));
            }
            for arg in args {
                require_column(arg)?;
            }
        }
        "SummingMergeTree" => {
            for arg in args {
                require_column(arg)?;
            }
        }
        "CollapsingMergeTree" => {
            if args.len() != 1 {
                return Err(ClickHouseError::bad_arguments(
                    "CollapsingMergeTree takes exactly one sign column",
                    span,
                ));
            }
            require_column(&args[0])?;
        }
        "VersionedCollapsingMergeTree" => {
            if args.len() != 2 {
                return Err(ClickHouseError::bad_arguments(
                    "VersionedCollapsingMergeTree takes a sign and a version column",
                    span,
                ));
            }
            require_column(&args[0])?;
            require_column(&args[1])?;
        }
        "GraphiteMergeTree" => {
            if args.len() != 1 || args[0].as_string().is_none() {
                return Err(ClickHouseError::bad_arguments(
                    "GraphiteMergeTree takes one config section string",
                    span,
                ));
            }
        }
        "Join" => {
            if args.len() < 3 {
                return Err(ClickHouseError::bad_arguments(
                    "Join takes a strictness, a type and at least one key column",
                    span,
                ));
            }
            for arg in &args[2..] {
                require_column(arg)?;
            }
        }
        "Buffer" => {
            if args.len() < 2 {
                return Err(ClickHouseError::bad_arguments(
                    "Buffer takes a database and a target table",
                    span,
                ));
            }
        }
        "Distributed" => {
            // `Distributed(cluster, database, table[, sharding_key])`
            // (`FR-CH-101`). The cluster argument is resolved through the live
            // control-plane topology at CREATE time, so an unknown cluster is a
            // named `36` before the table becomes durable.
            if args.len() < 3 || args.len() > 4 {
                return Err(ClickHouseError::bad_arguments(
                    "Distributed takes a cluster, a database, a table and an optional sharding key",
                    span,
                ));
            }
            let name_arg = |arg: &EngineArg, what: &str| -> Result<String, ClickHouseError> {
                arg.as_string()
                    .or_else(|| arg.as_ident())
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
                    .ok_or_else(|| {
                        ClickHouseError::bad_arguments(
                            format!("Distributed {what} must be a name"),
                            span,
                        )
                    })
            };
            let cluster = name_arg(&args[0], "cluster")?;
            name_arg(&args[1], "database")?;
            name_arg(&args[2], "table")?;
            if let Some(key) = args.get(3) {
                if key.as_ident().is_none() {
                    return Err(ClickHouseError::bad_arguments(
                        "Distributed sharding key must name a column",
                        span,
                    ));
                }
            }
            clusters.resolve_cluster(&cluster)?;
        }
        _ => unreachable!("canonical_engine covered every name"),
    }
    if replicated {
        let path = all_args[0]
            .as_string()
            .expect("replicated path checked above");
        let replica = all_args[1]
            .as_string()
            .expect("replicated replica checked above");
        clusters.replication_target(path, replica, database, table_name)?;
    }
    Ok(engine)
}

fn engine_clause_refusal(
    engine: &str,
    clause: &str,
    span: Span,
) -> ClickHouseError {
    ClickHouseError::bad_arguments(
        format!("engine {engine} does not support {clause}"),
        span,
    )
}

fn resolve_ttl_clauses(
    clauses: &[TtlClause],
    table: &ColumnarTableInfo,
    timezone: &str,
) -> Result<Vec<columnar_ir::TtlClause>, ClickHouseError> {
    let mut out = Vec::new();
    for clause in clauses {
        let column = find_column(table, &clause.column.name)
            .ok_or_else(|| ClickHouseError::unknown_identifier(&clause.column.name, clause.span))?;
        if !matches!(column.domain, ValueDomain::Date | ValueDomain::DateTime) {
            return Err(ClickHouseError::at(
                TYPE_MISMATCH,
                format!(
                    "TTL column {} is {} but must be Date or DateTime",
                    column.name,
                    column.domain.report_name()
                ),
                clause.span,
            ));
        }
        let interval_seconds = clause.interval.seconds().ok_or_else(|| {
            ClickHouseError::bad_arguments(
                "TTL calendar intervals (MONTH/YEAR) are not supported; use DAY or WEEK",
                clause.span,
            )
        })?;
        let action = match &clause.action {
            TtlAction::Delete => columnar_ir::TtlAction::Delete,
            TtlAction::Recompress(codec) => columnar_ir::TtlAction::Recompress {
                codec: normalize_codec(codec, clause.span)?,
            },
            TtlAction::MoveToVolume(volume) => columnar_ir::TtlAction::MoveToVolume {
                volume: volume.clone(),
            },
            TtlAction::MoveToDisk(disk) => columnar_ir::TtlAction::MoveToDisk {
                disk: disk.clone(),
            },
        };
        out.push(columnar_ir::TtlClause {
            column: column.name.clone(),
            interval_seconds,
            timezone: timezone.to_string(),
            action,
        });
    }
    Ok(out)
}

/// Validate one parsed `CODEC(...)` chain against the column domain and return
/// its canonical spelling. Unknown names and the unsupported `LZ4HC` are `48`;
/// bad parameters and an unsupported transform domain are `36`; a bad codec is
/// never accepted and then ignored (`FR-CH-088`).
fn resolve_codec(
    spec: Option<&crate::ast::CodecSpec>,
    domain: &ValueDomain,
) -> Result<Option<String>, ClickHouseError> {
    let Some(spec) = spec else {
        return Ok(None);
    };
    let text = spec
        .elements
        .iter()
        .map(|element| {
            if element.params.is_empty() {
                element.name.clone()
            } else {
                let params: Vec<String> = element.params.iter().map(|p| p.to_string()).collect();
                format!("{}({})", element.name, params.join(", "))
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    let chain = spacestorage_query::codecs::CodecChain::parse(&text).map_err(|error| {
        let code = if error.not_implemented() {
            NOT_IMPLEMENTED
        } else {
            BAD_ARGUMENTS
        };
        ClickHouseError::at(code, error.message(), spec.span)
    })?;
    chain
        .validate_for_domain(domain)
        .map_err(|error| ClickHouseError::at(BAD_ARGUMENTS, error.message(), spec.span))?;
    Ok(Some(chain.display()))
}

fn normalize_codec(codec: &str, span: Span) -> Result<String, ClickHouseError> {
    let upper = codec.to_ascii_uppercase();
    match upper.as_str() {
        "NONE" | "LZ4" | "ZSTD" => Ok(upper),
        other => Err(ClickHouseError::bad_arguments(
            format!("TTL RECOMPRESS codec {other} is not supported"),
            span,
        )),
    }
}

/// Accept `UTC` or a fixed `±HH:MM` offset. A named zone needing a real tz
/// database is refused by name instead of being silently treated as UTC.
fn normalize_timezone(value: &str, span: Span) -> Result<String, ClickHouseError> {
    if value.eq_ignore_ascii_case("UTC") {
        return Ok("UTC".into());
    }
    let bytes = value.as_bytes();
    if bytes.len() == 6
        && (bytes[0] == b'+' || bytes[0] == b'-')
        && bytes[3] == b':'
        && bytes[1..3].iter().all(u8::is_ascii_digit)
        && bytes[4..6].iter().all(u8::is_ascii_digit)
    {
        let hours: u32 = value[1..3].parse().unwrap_or(99);
        let minutes: u32 = value[4..6].parse().unwrap_or(99);
        if hours <= 23 && minutes <= 59 {
            return Ok(value.to_string());
        }
    }
    Err(ClickHouseError::bad_arguments(
        format!("time zone {value} is not supported; use UTC or a fixed ±HH:MM offset"),
        span,
    ))
}

fn is_unsigned(domain: &ValueDomain) -> bool {
    matches!(
        domain,
        ValueDomain::Uint8 | ValueDomain::Uint16 | ValueDomain::Uint32 | ValueDomain::Uint64
    )
}

fn comparable(left: &ValueDomain, right: &ValueDomain) -> bool {
    left == right || spacestorage_query::coerce::implicit_compatible(left, right)
}

fn coerce(
    expr: BoundExpr,
    domain: ValueDomain,
    span: Span,
) -> Result<BoundExpr, ClickHouseError> {
    match expr {
        BoundExpr::Literal(value) => coerce_value(value, domain, span).map(BoundExpr::Literal),
        // A signed literal parses as unary minus, so fold it before domain
        // checking or `-129` would look like `129` and pass an Int8 column.
        BoundExpr::Unary {
            op: UnaryOp::Neg,
            expr: inner,
        } => match *inner {
            BoundExpr::Literal(value) => {
                let value = negate_literal(value, span)?;
                coerce_value(value, domain, span).map(BoundExpr::Literal)
            }
            other => Ok(BoundExpr::Unary {
                op: UnaryOp::Neg,
                expr: Box::new(coerce(other, domain, span)?),
            }),
        },
        other => Ok(other),
    }
}

fn negate_literal(value: LiteralValue, span: Span) -> Result<LiteralValue, ClickHouseError> {
    match value {
        LiteralValue::Int(value) => value
            .checked_neg()
            .map(LiteralValue::Int)
            .ok_or_else(|| overflow(ValueDomain::Int64, span)),
        LiteralValue::UInt(value) => {
            if value <= i64::MAX as u64 {
                Ok(LiteralValue::Int(-(value as i64)))
            } else {
                Err(overflow(ValueDomain::Int64, span))
            }
        }
        LiteralValue::Float(value) => Ok(LiteralValue::Float(-value)),
        other => Err(ClickHouseError::type_mismatch(
            literal_domain(&other).report_name(),
            "signed number",
            span,
        )),
    }
}

fn coerce_value(
    value: LiteralValue,
    domain: ValueDomain,
    span: Span,
) -> Result<LiteralValue, ClickHouseError> {
    use spacestorage_types::{DecimalValue, Int256, Uint256};
    let bad = |message: String| ClickHouseError::bad_arguments(message, span);
    // `ValueDomain` is no longer `Copy`, so match on a clone and keep `domain`
    // owned for the arms that do not rebind it.
    match (value, domain.clone()) {
        // `FR-CH-047`: only a Nullable column accepts an explicit NULL; every
        // plain column refuses it with the documented `36` bad-argument error
        // instead of silently storing a zero.
        (LiteralValue::Null, ValueDomain::Nullable { .. }) => Ok(LiteralValue::Null),
        (LiteralValue::Null, domain) => Err(ClickHouseError::bad_arguments(
            format!(
                "NULL is not allowed in non-Nullable column of type {}",
                domain.clickhouse_type_name()
            ),
            span,
        )),
        (value, ValueDomain::Nullable { inner }) => coerce_value(value, *inner, span),
        (value, ValueDomain::LowCardinality { inner, .. }) => {
            coerce_value(value, *inner, span)
        }
        (LiteralValue::Array(items), ValueDomain::Array { inner, .. }) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(coerce_value(item, inner.as_ref().clone(), span)?);
            }
            Ok(LiteralValue::Array(out))
        }
        (LiteralValue::Tuple(items), ValueDomain::Tuple { fields, .. }) => {
            if fields.len() != items.len() {
                return Err(ClickHouseError::bad_arguments(
                    format!(
                        "tuple has {} elements but the column type has {}",
                        items.len(),
                        fields.len()
                    ),
                    span,
                ));
            }
            let mut out = Vec::with_capacity(items.len());
            for (item, field) in items.into_iter().zip(fields) {
                out.push(coerce_value(item, field, span)?);
            }
            Ok(LiteralValue::Tuple(out))
        }
        (LiteralValue::Map(pairs), ValueDomain::Map { key, value: val, .. }) => {
            let mut out = Vec::with_capacity(pairs.len());
            let mut seen = std::collections::BTreeSet::new();
            for (k, v) in pairs {
                let k = coerce_value(k, (*key).clone(), span)?;
                if !seen.insert(k.canonical_key()) {
                    return Err(ClickHouseError::bad_arguments(
                        "Map literal has a duplicate key",
                        span,
                    ));
                }
                let v = coerce_value(v, (*val).clone(), span)?;
                out.push((k, v));
            }
            Ok(LiteralValue::Map(out))
        }
        // -- bounded JSON / Variant / Dynamic (FR-CH-053/172) ------------------
        (LiteralValue::Json(value), domain @ ValueDomain::Json { .. }) => {
            validate_json(&value, &domain, span)?;
            Ok(LiteralValue::Json(value))
        }
        (LiteralValue::String(text), domain @ ValueDomain::Json { .. }) => {
            let value: serde_json::Value = serde_json::from_str(&text).map_err(|error| {
                ClickHouseError::bad_arguments(format!("invalid JSON value: {error}"), span)
            })?;
            validate_json(&value, &domain, span)?;
            Ok(LiteralValue::Json(value))
        }
        (value, ValueDomain::Variant { types, .. }) => {
            coerce_variant(value, &types, span)
        }
        (value, ValueDomain::Dynamic { max_types }) => {
            let tag = value_domain_tag(&value);
            if max_types == 0 {
                return Err(ClickHouseError::bad_arguments(
                    "Dynamic column has max_types = 0",
                    span,
                ));
            }
            Ok(LiteralValue::Dynamic {
                type_name: tag,
                value: Box::new(value),
            })
        }
        // `SimpleAggregateFunction(func, T)` stores `T`; the function is
        // applied only on merge, so literal coercion is exactly `T`'s.
        (value, ValueDomain::SimpleAggregateFunction { arg, .. }) => {
            coerce_value(value, *arg, span)
        }
        (
            LiteralValue::AggregateState {
                function,
                version,
                values,
            },
            ValueDomain::AggregateFunction {
                function: expected,
                args,
            },
        ) => {
            if !function.eq_ignore_ascii_case(&expected) {
                return Err(ClickHouseError::at(
                    crate::refusal::TYPE_MISMATCH,
                    format!(
                        "aggregate state is {function} but the column is AggregateFunction({expected})"
                    ),
                    span,
                ));
            }
            if args.is_empty() && !function.eq_ignore_ascii_case("count") {
                return Err(ClickHouseError::bad_arguments(
                    "AggregateFunction state column is missing its argument types",
                    span,
                ));
            }
            Ok(LiteralValue::AggregateState {
                function,
                version,
                values,
            })
        }
        (value, domain @ ValueDomain::AggregateFunction { .. }) => {
            Err(ClickHouseError::type_mismatch(
                literal_domain(&value).report_name(),
                domain.report_name(),
                span,
            ))
        }
        (value, domain @ (ValueDomain::Array { .. } | ValueDomain::Tuple { .. } | ValueDomain::Map { .. })) => {
            Err(ClickHouseError::type_mismatch(
                value.domain().report_name(),
                domain.report_name(),
                span,
            ))
        }
        // -- 64-bit and smaller integers (W1) ---------------------------------
        (LiteralValue::Int(value), domain) if is_integer(&domain) => {
            check_integer(value, domain, span)
        }
        (LiteralValue::UInt(value), domain) if is_integer(&domain) => {
            let value = i64::try_from(value).map_err(|_| overflow(domain.clone(), span))?;
            check_integer(value, domain, span)
        }
        // -- W3 wide integers (FR-CH-041) -------------------------------------
        (LiteralValue::Int(value), ValueDomain::Int128) => Ok(LiteralValue::Int128(value as i128)),
        (LiteralValue::Int(value), ValueDomain::Int256) => {
            Ok(LiteralValue::Int256(Int256::from_i128(value as i128)))
        }
        (LiteralValue::UInt(value), ValueDomain::Uint128) => {
            Ok(LiteralValue::UInt128(value as u128))
        }
        (LiteralValue::UInt(value), ValueDomain::Uint256) => {
            Ok(LiteralValue::UInt256(Uint256::from_u128(value as u128)))
        }
        (LiteralValue::UInt(value), ValueDomain::Int128) => {
            let value = i128::try_from(value)
                .map_err(|_| overflow(ValueDomain::Int128, span))?;
            Ok(LiteralValue::Int128(value))
        }
        (LiteralValue::UInt(value), ValueDomain::Int256) => Ok(LiteralValue::Int256(
            Int256::from_le_bytes(Uint256::from_u128(value as u128).to_le_bytes()),
        )),
        (LiteralValue::Int(value), ValueDomain::Uint128) if value < 0 => {
            Err(overflow(ValueDomain::Uint128, span))
        }
        (LiteralValue::Int(value), ValueDomain::Uint256) if value < 0 => {
            Err(overflow(ValueDomain::Uint256, span))
        }
        (LiteralValue::Int(value), ValueDomain::Uint128) => Ok(LiteralValue::UInt128(value as u128)),
        (LiteralValue::Int(value), ValueDomain::Uint256) => {
            Ok(LiteralValue::UInt256(Uint256::from_u128(value as u128)))
        }
        (LiteralValue::String(value), ValueDomain::Int128) => value
            .trim()
            .parse::<i128>()
            .map(LiteralValue::Int128)
            .map_err(|_| bad(format!("{value} is not an Int128"))),
        (LiteralValue::String(value), ValueDomain::Uint128) => value
            .trim()
            .parse::<u128>()
            .map(LiteralValue::UInt128)
            .map_err(|_| bad(format!("{value} is not a UInt128"))),
        (LiteralValue::String(value), ValueDomain::Int256) => Int256::from_decimal_str(value.trim())
            .map(LiteralValue::Int256)
            .ok_or_else(|| bad(format!("{value} is not an Int256"))),
        (LiteralValue::String(value), ValueDomain::Uint256) => {
            Uint256::from_decimal_str(value.trim())
                .map(LiteralValue::UInt256)
                .ok_or_else(|| bad(format!("{value} is not a UInt256")))
        }
        // -- floats -----------------------------------------------------------
        (LiteralValue::Float(value), ValueDomain::Float64) => {
            if value.is_finite() {
                Ok(LiteralValue::Float(value))
            } else {
                Err(ClickHouseError::bad_arguments("non-finite float", span))
            }
        }
        (LiteralValue::Float(value), ValueDomain::Float32) => {
            if value.is_finite() {
                Ok(LiteralValue::Float32(value as f32))
            } else {
                Err(ClickHouseError::bad_arguments("non-finite float", span))
            }
        }
        (LiteralValue::Int(value), ValueDomain::Float64) => Ok(LiteralValue::Float(value as f64)),
        (LiteralValue::UInt(value), ValueDomain::Float64) => Ok(LiteralValue::Float(value as f64)),
        (LiteralValue::Int(value), ValueDomain::Float32) => {
            Ok(LiteralValue::Float32(value as f32))
        }
        (LiteralValue::UInt(value), ValueDomain::Float32) => {
            Ok(LiteralValue::Float32(value as f32))
        }
        (LiteralValue::Float(value), domain) if is_integer(&domain) => {
            if value.fract() == 0.0 && value >= i64::MIN as f64 && value <= i64::MAX as f64 {
                check_integer(value as i64, domain, span)
            } else {
                Err(overflow(domain, span))
            }
        }
        // -- Bool -------------------------------------------------------------
        (LiteralValue::Int(value), ValueDomain::Bool) => match value {
            0 => Ok(LiteralValue::Bool(false)),
            1 => Ok(LiteralValue::Bool(true)),
            other => Err(bad(format!("{other} is not a Bool"))),
        },
        (LiteralValue::UInt(value), ValueDomain::Bool) => match value {
            0 => Ok(LiteralValue::Bool(false)),
            1 => Ok(LiteralValue::Bool(true)),
            other => Err(bad(format!("{other} is not a Bool"))),
        },
        (LiteralValue::String(value), ValueDomain::Bool) => match value.trim().to_ascii_lowercase().as_str() {
            "0" | "false" => Ok(LiteralValue::Bool(false)),
            "1" | "true" => Ok(LiteralValue::Bool(true)),
            _ => Err(bad(format!("{value} is not a Bool"))),
        },
        // -- strings ----------------------------------------------------------
        (LiteralValue::String(value), ValueDomain::Utf8 | ValueDomain::Bytes) => {
            Ok(LiteralValue::String(value))
        }
        (LiteralValue::String(value), ValueDomain::FixedString { len }) => {
            if value.len() > len as usize {
                return Err(ClickHouseError::bad_arguments(
                    format!("value is longer than FixedString({len})"),
                    span,
                ));
            }
            let mut bytes = vec![0u8; len as usize];
            bytes[..value.len()].copy_from_slice(value.as_bytes());
            Ok(LiteralValue::FixedString(bytes))
        }
        // -- UUID -------------------------------------------------------------
        (LiteralValue::String(value), ValueDomain::Uuid) => uuid::Uuid::parse_str(value.trim())
            .map(|uuid| LiteralValue::Uuid(*uuid.as_bytes()))
            .map_err(|_| bad(format!("{value} is not a UUID"))),
        // -- IP ---------------------------------------------------------------
        (LiteralValue::String(value), ValueDomain::Ipv4) => value
            .trim()
            .parse::<std::net::Ipv4Addr>()
            .map(|address| LiteralValue::Ipv4(u32::from_be_bytes(address.octets())))
            .map_err(|_| bad(format!("{value} is not an IPv4 address"))),
        (LiteralValue::String(value), ValueDomain::Ipv6) => value
            .trim()
            .parse::<std::net::Ipv6Addr>()
            .map(|address| LiteralValue::Ipv6(address.octets()))
            .map_err(|_| bad(format!("{value} is not an IPv6 address"))),
        // -- date / time ------------------------------------------------------
        (LiteralValue::String(value), ValueDomain::Date) => {
            Ok(LiteralValue::Date(parse_date(&value, span)?))
        }
        (LiteralValue::String(value), ValueDomain::DateTime) => {
            Ok(LiteralValue::DateTime(parse_datetime(&value, span)?))
        }
        (LiteralValue::String(value), ValueDomain::Date32) => {
            Ok(LiteralValue::Date32(parse_date(&value, span)?))
        }
        (LiteralValue::Int(value), ValueDomain::Date32) => {
            let days = i32::try_from(value)
                .map_err(|_| overflow(ValueDomain::Date32, span))?;
            Ok(LiteralValue::Date32(days))
        }
        (LiteralValue::UInt(value), ValueDomain::Date32) => {
            let days = i32::try_from(value)
                .map_err(|_| overflow(ValueDomain::Date32, span))?;
            Ok(LiteralValue::Date32(days))
        }
        (LiteralValue::String(value), ValueDomain::DateTime64 { precision, .. }) => {
            Ok(LiteralValue::DateTime64 {
                ticks: parse_datetime64(&value, precision, span)?,
                precision,
            })
        }
        (LiteralValue::Int(ticks), ValueDomain::DateTime64 { precision, .. }) => {
            Ok(LiteralValue::DateTime64 { ticks, precision })
        }
        (LiteralValue::UInt(ticks), ValueDomain::DateTime64 { precision, .. }) => {
            let ticks = i64::try_from(ticks)
                .map_err(|_| ClickHouseError::bad_arguments("DateTime64 overflow", span))?;
            Ok(LiteralValue::DateTime64 { ticks, precision })
        }
        // -- Decimal ----------------------------------------------------------
        (literal, ValueDomain::Decimal { precision, scale }) => {
            let text = match literal {
                LiteralValue::String(value) => value,
                LiteralValue::Int(value) => value.to_string(),
                LiteralValue::UInt(value) => value.to_string(),
                LiteralValue::Float(value) if value.is_finite() => format!("{value}"),
                LiteralValue::Float(_) => {
                    return Err(ClickHouseError::bad_arguments("non-finite float", span))
                }
                other => {
                    return Err(ClickHouseError::type_mismatch(
                        literal_domain(&other).report_name(),
                        ValueDomain::Decimal { precision, scale }.report_name(),
                        span,
                    ))
                }
            };
            DecimalValue::parse(&text, precision, scale)
                .map(LiteralValue::Decimal)
                .map_err(|error| bad(error.to_string()))
        }
        // -- Enum -------------------------------------------------------------
        (LiteralValue::String(name), ValueDomain::Enum8 { mapping } | ValueDomain::Enum16 { mapping }) => {
            let value = mapping
                .value_for(&name)
                .ok_or_else(|| bad(format!("unknown Enum value {name}")))?;
            Ok(LiteralValue::Enum { value, name })
        }
        (LiteralValue::Int(value), ValueDomain::Enum8 { mapping } | ValueDomain::Enum16 { mapping }) => {
            let value = i16::try_from(value).map_err(|_| bad(format!("{value} is not an Enum value")))?;
            let name = mapping
                .name_for(value)
                .ok_or_else(|| bad(format!("unknown Enum value {value}")))?
                .to_string();
            Ok(LiteralValue::Enum { value, name })
        }
        (LiteralValue::UInt(value), ValueDomain::Enum8 { mapping } | ValueDomain::Enum16 { mapping }) => {
            let value = i16::try_from(value).map_err(|_| bad(format!("{value} is not an Enum value")))?;
            let name = mapping
                .name_for(value)
                .ok_or_else(|| bad(format!("unknown Enum value {value}")))?
                .to_string();
            Ok(LiteralValue::Enum { value, name })
        }
        (value, other) => Err(ClickHouseError::type_mismatch(
            literal_domain(&value).report_name(),
            other.report_name(),
            span,
        )),
    }
}

/// Parse `YYYY-MM-DD HH:MM:SS[.fraction]` into `10^-precision` ticks.
/// Enforce the declared `JSON(...)` budgets and typed paths on one document
/// (`025` FR-CH-053/172). Every violation is a named `36`; no path/value is
/// silently dropped or coerced to `String`.
fn validate_json(
    value: &serde_json::Value,
    domain: &ValueDomain,
    span: Span,
) -> Result<(), ClickHouseError> {
    let ValueDomain::Json {
        typed_paths,
        max_dynamic_paths,
        max_dynamic_types,
        max_dynamic_depth,
    } = domain
    else {
        return Ok(());
    };
    for (path, ty) in typed_paths {
        let Some(found) = json_path(value, path) else {
            continue;
        };
        let literal = json_to_literal(found);
        coerce_value(literal, ty.clone(), span).map_err(|error| {
            ClickHouseError::at(
                error.code,
                format!("JSON typed path {path}: {}", error.message),
                span,
            )
        })?;
    }
    let depth = json_depth(value);
    if depth > *max_dynamic_depth as usize {
        return Err(ClickHouseError::bad_arguments(
            format!(
                "JSON value nests {depth} levels; the declared max_dynamic_depth is {max_dynamic_depth}"
            ),
            span,
        ));
    }
    let typed_roots: std::collections::BTreeSet<&str> = typed_paths
        .iter()
        .filter_map(|(path, _)| path.split('.').next())
        .collect();
    let mut paths = std::collections::BTreeSet::new();
    collect_json_paths(value, "", &typed_roots, &mut paths);
    if paths.len() as u64 > u64::from(*max_dynamic_paths) {
        return Err(ClickHouseError::bad_arguments(
            format!(
                "JSON value has {} dynamic paths; the declared max_dynamic_paths is {max_dynamic_paths}",
                paths.len()
            ),
            span,
        ));
    }
    let mut types = std::collections::BTreeSet::new();
    collect_json_types(value, &mut types);
    if types.len() as u64 > u64::from(*max_dynamic_types) {
        return Err(ClickHouseError::bad_arguments(
            format!(
                "JSON value has {} dynamic types; the declared max_dynamic_types is {max_dynamic_types}",
                types.len()
            ),
            span,
        ));
    }
    Ok(())
}

fn json_path<'a>(value: &'a serde_json::Value, path: &str) -> Option<&'a serde_json::Value> {
    let mut current = value;
    for segment in path.split('.') {
        current = current.get(segment)?;
    }
    Some(current)
}

fn json_to_literal(value: &serde_json::Value) -> LiteralValue {
    match value {
        serde_json::Value::Null => LiteralValue::Null,
        serde_json::Value::Bool(value) => LiteralValue::Bool(*value),
        serde_json::Value::Number(number) => {
            if let Some(value) = number.as_i64() {
                LiteralValue::Int(value)
            } else if let Some(value) = number.as_u64() {
                LiteralValue::UInt(value)
            } else {
                LiteralValue::Float(number.as_f64().unwrap_or(0.0))
            }
        }
        serde_json::Value::String(value) => LiteralValue::String(value.clone()),
        serde_json::Value::Array(items) => {
            LiteralValue::Array(items.iter().map(json_to_literal).collect())
        }
        serde_json::Value::Object(_) => LiteralValue::Json(value.clone()),
    }
}

fn json_depth(value: &serde_json::Value) -> usize {
    match value {
        serde_json::Value::Object(map) => {
            1 + map.values().map(json_depth).max().unwrap_or(0)
        }
        serde_json::Value::Array(items) => {
            1 + items.iter().map(json_depth).max().unwrap_or(0)
        }
        _ => 0,
    }
}

fn collect_json_paths(
    value: &serde_json::Value,
    prefix: &str,
    typed_roots: &std::collections::BTreeSet<&str>,
    out: &mut std::collections::BTreeSet<String>,
) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, child) in map {
                let path = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                if prefix.is_empty() && typed_roots.contains(key.as_str()) {
                    // A declared typed path is not a dynamic path.
                    if matches!(child, serde_json::Value::Object(_) | serde_json::Value::Array(_)) {
                        collect_json_paths(child, &path, typed_roots, out);
                    }
                    continue;
                }
                if matches!(child, serde_json::Value::Object(_) | serde_json::Value::Array(_)) {
                    collect_json_paths(child, &path, typed_roots, out);
                } else {
                    out.insert(path);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for child in items {
                collect_json_paths(child, prefix, typed_roots, out);
            }
        }
        _ => {
            if !prefix.is_empty() {
                out.insert(prefix.to_string());
            }
        }
    }
}

fn collect_json_types(
    value: &serde_json::Value,
    out: &mut std::collections::BTreeSet<&'static str>,
) {
    match value {
        serde_json::Value::Null => {
            out.insert("Null");
        }
        serde_json::Value::Bool(_) => {
            out.insert("Bool");
        }
        serde_json::Value::Number(number) => {
            if number.as_i64().is_some() {
                out.insert("Int64");
            } else if number.as_u64().is_some() {
                out.insert("UInt64");
            } else {
                out.insert("Float64");
            }
        }
        serde_json::Value::String(_) => {
            out.insert("String");
        }
        serde_json::Value::Array(items) => {
            out.insert("Array");
            for item in items {
                collect_json_types(item, out);
            }
        }
        serde_json::Value::Object(map) => {
            out.insert("Object");
            for child in map.values() {
                collect_json_types(child, out);
            }
        }
    }
}

/// Coerce a literal into one declared `Variant(T1, …)` alternative, keeping the
/// chosen type tag (`025` FR-CH-053). An unmatched type is a named `36`.
fn coerce_variant(
    value: LiteralValue,
    types: &[ValueDomain],
    span: Span,
) -> Result<LiteralValue, ClickHouseError> {
    if let LiteralValue::Variant { type_name, value } = value {
        for ty in types {
            if ty.clickhouse_type_name() == type_name {
                return Ok(LiteralValue::Variant {
                    type_name,
                    value: Box::new(coerce_value(*value, ty.clone(), span)?),
                });
            }
        }
        return Err(ClickHouseError::bad_arguments(
            format!("Variant value {type_name} is not one of the declared alternatives"),
            span,
        ));
    }
    for ty in types {
        if let Ok(coerced) = coerce_value(value.clone(), ty.clone(), span) {
            return Ok(LiteralValue::Variant {
                type_name: ty.clickhouse_type_name(),
                value: Box::new(coerced),
            });
        }
    }
    Err(ClickHouseError::bad_arguments(
        format!(
            "value of type {} does not match any Variant alternative ({})",
            value_domain_tag(&value),
            types
                .iter()
                .map(ValueDomain::clickhouse_type_name)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        span,
    ))
}

/// The declared ClickHouse type name inferred from a literal; used as the
/// `Dynamic` per-value tag.
fn value_domain_tag(value: &LiteralValue) -> String {
    value.domain().clickhouse_type_name()
}

fn parse_datetime64(value: &str, precision: u8, span: Span) -> Result<i64, ClickHouseError> {
    let (base, fraction) = match value.trim().split_once('.') {
        Some((base, fraction)) => (base, Some(fraction)),
        None => (value.trim(), None),
    };
    let seconds = parse_datetime(base, span)?;
    let scale = 10i64
        .checked_pow(precision as u32)
        .ok_or_else(|| ClickHouseError::bad_arguments("DateTime64 precision overflow", span))?;
    let mut ticks = seconds
        .checked_mul(scale)
        .ok_or_else(|| ClickHouseError::bad_arguments("DateTime64 overflow", span))?;
    if let Some(fraction) = fraction {
        if !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(ClickHouseError::bad_arguments(
                format!("invalid DateTime64 fraction {fraction}"),
                span,
            ));
        }
        if fraction.len() > precision as usize {
            return Err(ClickHouseError::bad_arguments(
                format!(
                    "DateTime64({precision}) cannot store {} fractional digits",
                    fraction.len()
                ),
                span,
            ));
        }
        let mut digits = fraction.to_string();
        while digits.len() < precision as usize {
            digits.push('0');
        }
        let fraction: i64 = digits
            .parse()
            .map_err(|_| ClickHouseError::bad_arguments("DateTime64 fraction overflow", span))?;
        ticks = ticks
            .checked_add(fraction)
            .ok_or_else(|| ClickHouseError::bad_arguments("DateTime64 overflow", span))?;
    }
    Ok(ticks)
}

fn check_integer(value: i64, domain: ValueDomain, span: Span) -> Result<LiteralValue, ClickHouseError> {
    let fits = match domain {
        ValueDomain::Int8 => (-128..=127).contains(&value),
        ValueDomain::Int16 => (-32_768..=32_767).contains(&value),
        ValueDomain::Int32 => (i32::MIN as i64..=i32::MAX as i64).contains(&value),
        ValueDomain::Int64 => true,
        ValueDomain::Uint8 => (0..=255).contains(&value),
        ValueDomain::Uint16 => (0..=65_535).contains(&value),
        ValueDomain::Uint32 => (0..=u32::MAX as i64).contains(&value),
        ValueDomain::Uint64 => value >= 0,
        _ => false,
    };
    if !fits {
        return Err(overflow(domain, span));
    }
    if is_unsigned(&domain) {
        Ok(LiteralValue::UInt(value as u64))
    } else {
        Ok(LiteralValue::Int(value))
    }
}

fn overflow(domain: ValueDomain, span: Span) -> ClickHouseError {
    ClickHouseError::bad_arguments(
        format!("value does not fit {}", domain.report_name()),
        span,
    )
}

fn is_literal_constructor(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "array" | "tuple" | "map"
    )
}

fn literal_constructor(
    name: &str,
    args: &[Expr],
    span: Span,
) -> Result<LiteralValue, ClickHouseError> {
    let mut literals = Vec::with_capacity(args.len());
    for arg in args {
        match arg {
            Expr::Literal(literal, _) => literals.push(default_literal(literal, span)?),
            _ => {
                return Err(ClickHouseError::at(
                    BAD_ARGUMENTS,
                    format!(
                        "{}() needs constant arguments; expressions are not implemented",
                        name.to_ascii_lowercase()
                    ),
                    span,
                ))
            }
        }
    }
    match name.to_ascii_lowercase().as_str() {
        "array" => Ok(LiteralValue::Array(literals)),
        "tuple" => Ok(LiteralValue::Tuple(literals)),
        "map" => {
            if literals.len() % 2 != 0 {
                return Err(ClickHouseError::bad_arguments(
                    "map() needs an even number of arguments",
                    span,
                ));
            }
            let mut pairs = Vec::with_capacity(literals.len() / 2);
            let mut iter = literals.into_iter();
            while let (Some(key), Some(value)) = (iter.next(), iter.next()) {
                pairs.push((key, value));
            }
            Ok(LiteralValue::Map(pairs))
        }
        _ => unreachable!("guarded by is_literal_constructor"),
    }
}

fn default_literal(literal: &Literal, span: Span) -> Result<LiteralValue, ClickHouseError> {
    match literal {
        Literal::Integer(value) => {
            if *value < 0 {
                Ok(LiteralValue::Int(
                    i64::try_from(*value)
                        .map_err(|_| ClickHouseError::bad_arguments("value does not fit the column type", span))?,
                ))
            } else if *value <= i64::MAX as i128 {
                Ok(LiteralValue::Int(*value as i64))
            } else {
                Ok(LiteralValue::UInt(
                    u64::try_from(*value)
                        .map_err(|_| ClickHouseError::bad_arguments("value does not fit the column type", span))?,
                ))
            }
        }
        Literal::Float(value) => Ok(LiteralValue::Float(*value)),
        Literal::String(value) => Ok(LiteralValue::String(value.clone())),
        Literal::Date(value) => Ok(LiteralValue::Date(*value)),
        Literal::DateTime(value) => Ok(LiteralValue::DateTime(*value)),
        Literal::Null => Ok(LiteralValue::Null),
        Literal::Array(items) => Ok(LiteralValue::Array(
            items
                .iter()
                .map(|item| default_literal(item, span))
                .collect::<Result<Vec<_>, _>>()?,
        )),
        Literal::Tuple(items) => Ok(LiteralValue::Tuple(
            items
                .iter()
                .map(|item| default_literal(item, span))
                .collect::<Result<Vec<_>, _>>()?,
        )),
        Literal::Map(pairs) => Ok(LiteralValue::Map(
            pairs
                .iter()
                .map(|(key, value)| {
                    Ok((
                        default_literal(key, span)?,
                        default_literal(value, span)?,
                    ))
                })
                .collect::<Result<Vec<_>, ClickHouseError>>()?,
        )),
    }
}

fn domain_for_type(ty: TypeName) -> ValueDomain {
    domain_for_type_at(ty, 0)
}

fn domain_for_type_at(ty: TypeName, depth: u16) -> ValueDomain {
    match ty {
        TypeName::UInt8 => ValueDomain::Uint8,
        TypeName::UInt16 => ValueDomain::Uint16,
        TypeName::UInt32 => ValueDomain::Uint32,
        TypeName::UInt64 => ValueDomain::Uint64,
        TypeName::UInt128 => ValueDomain::Uint128,
        TypeName::UInt256 => ValueDomain::Uint256,
        TypeName::Int8 => ValueDomain::Int8,
        TypeName::Int16 => ValueDomain::Int16,
        TypeName::Int32 => ValueDomain::Int32,
        TypeName::Int64 => ValueDomain::Int64,
        TypeName::Int128 => ValueDomain::Int128,
        TypeName::Int256 => ValueDomain::Int256,
        TypeName::Float32 => ValueDomain::Float32,
        TypeName::Float64 => ValueDomain::Float64,
        TypeName::Bool => ValueDomain::Bool,
        TypeName::String => ValueDomain::Utf8,
        TypeName::Uuid => ValueDomain::Uuid,
        TypeName::Date => ValueDomain::Date,
        TypeName::Date32 => ValueDomain::Date32,
        TypeName::DateTime => ValueDomain::DateTime,
        TypeName::DateTime64 { precision, timezone } => {
            ValueDomain::DateTime64 { precision, timezone }
        }
        TypeName::Decimal { precision, scale } => ValueDomain::Decimal { precision, scale },
        TypeName::FixedString(len) => ValueDomain::FixedString {
            len: u32::try_from(len).unwrap_or(u32::MAX),
        },
        TypeName::Enum8(mapping) => ValueDomain::Enum8 { mapping },
        TypeName::Enum16(mapping) => ValueDomain::Enum16 { mapping },
        TypeName::Ipv4 => ValueDomain::Ipv4,
        TypeName::Ipv6 => ValueDomain::Ipv6,
        TypeName::Point => ValueDomain::Point,
        TypeName::Ring => ValueDomain::Ring,
        TypeName::Polygon => ValueDomain::Polygon,
        TypeName::MultiPolygon => ValueDomain::MultiPolygon,
        // `FR-CH-047/048`: wrappers stay in the same domain tree and are
        // normalised so `Nullable` is the outermost wrapper.
        TypeName::Nullable(inner) => {
            ValueDomain::wrap_nullable(domain_for_type_at(*inner, depth)).normalize()
        }
        TypeName::LowCardinality(inner) => ValueDomain::LowCardinality {
            inner: Box::new(domain_for_type_at(*inner, depth)),
            max_dictionary: spacestorage_types::DEFAULT_LOW_CARDINALITY_MAX_DICTIONARY,
        }
        .normalize(),
        // `FR-CH-049–052`: composites are one tree over `ValueDomain`; `Nested`
        // is the `Array(Tuple(…))` representation with named fields.
        TypeName::Array(inner) => ValueDomain::Array {
            inner: Box::new(domain_for_type_at(*inner, depth.saturating_add(1))),
            depth: depth.saturating_add(1),
        },
        TypeName::Tuple(fields, names) => ValueDomain::Tuple {
            fields: fields
                .into_iter()
                .map(|field| domain_for_type_at(field, depth.saturating_add(1)))
                .collect(),
            names,
            depth: depth.saturating_add(1),
            nested: false,
        },
        TypeName::Map(key, value) => ValueDomain::Map {
            key: Box::new(domain_for_type_at(*key, depth.saturating_add(1))),
            value: Box::new(domain_for_type_at(*value, depth.saturating_add(1))),
            depth: depth.saturating_add(1),
        },
        TypeName::Nested(fields) => ValueDomain::Array {
            inner: Box::new(ValueDomain::Tuple {
                fields: fields
                    .iter()
                    .map(|(_, ty)| {
                        domain_for_type_at(ty.clone(), depth.saturating_add(2))
                    })
                    .collect(),
                names: fields.into_iter().map(|(name, _)| Some(name)).collect(),
                depth: depth.saturating_add(2),
                nested: true,
            }),
            depth: depth.saturating_add(1),
        },
        TypeName::Json {
            typed_paths,
            max_dynamic_paths,
            max_dynamic_types,
            max_dynamic_depth,
        } => ValueDomain::Json {
            typed_paths: typed_paths
                .into_iter()
                .map(|(path, ty)| {
                    (path, domain_for_type_at(ty, depth.saturating_add(1)))
                })
                .collect(),
            max_dynamic_paths,
            max_dynamic_types,
            max_dynamic_depth,
        },
        TypeName::Variant(types) => ValueDomain::Variant {
            types: types
                .into_iter()
                .map(|ty| domain_for_type_at(ty, depth.saturating_add(1)))
                .collect(),
            max_types: spacestorage_types::MAX_VARIANT_TYPES,
        },
        TypeName::Dynamic { max_types } => ValueDomain::Dynamic { max_types },
        TypeName::AggregateFunction { function, args } => ValueDomain::AggregateFunction {
            function,
            args: args
                .into_iter()
                .map(|ty| domain_for_type_at(ty, depth.saturating_add(1)))
                .collect(),
        },
        TypeName::SimpleAggregateFunction { function, arg } => {
            ValueDomain::SimpleAggregateFunction {
                function,
                arg: Box::new(domain_for_type_at(*arg, depth.saturating_add(1))),
            }
        }
    }
}

fn find_column<'a>(
    descriptor: &'a ColumnarTableInfo,
    name: &str,
) -> Option<&'a ColumnDef> {
    descriptor.columns.iter().find(|column| column.name == name)
}

fn require_date_column(
    descriptor: &ColumnarTableInfo,
    ident: &Ident,
) -> Result<(), ClickHouseError> {
    let column = find_column(descriptor, &ident.name)
        .ok_or_else(|| ClickHouseError::unknown_identifier(&ident.name, ident.span))?;
    if matches!(column.domain, ValueDomain::Date | ValueDomain::DateTime) {
        Ok(())
    } else {
        Err(ClickHouseError::at(
            TYPE_MISMATCH,
            format!(
                "PARTITION BY column {} is {} but must be Date or DateTime",
                ident.name,
                column.domain.report_name()
            ),
            ident.span,
        ))
    }
}

fn check_table_name(
    name: &QualifiedName,
    descriptor: &ColumnarTableInfo,
) -> Result<(), ClickHouseError> {
    if let Some(database) = name.database() {
        if database != descriptor.database {
            return Err(ClickHouseError::unknown_database(database, name.span));
        }
    }
    if name.table() != descriptor.name {
        return Err(ClickHouseError::unknown_table(name.table(), Some(name.span)));
    }
    Ok(())
}

/// `T234`: map the ClickHouse `select_sequential_consistency` spelling onto the
/// product consistency vocabulary. `1`/`true`/`quorum` means quorum; `0`/`false`
/// means the local default; anything else is `36`.
fn sequential_consistency(
    value: &Literal,
    span: crate::span::Span,
) -> Result<&'static str, ClickHouseError> {
    let raw = match value {
        Literal::Integer(value) => match value {
            1 => return Ok("quorum"),
            0 => return Ok("local"),
            other => {
                return Err(ClickHouseError::at(
                    BAD_ARGUMENTS,
                    format!("unknown select_sequential_consistency {other}"),
                    span,
                ))
            }
        },
        Literal::String(value) => value.clone(),
        other => {
            return Err(ClickHouseError::at(
                BAD_ARGUMENTS,
                format!(
                    "select_sequential_consistency must be numeric, boolean or string, got {other:?}"
                ),
                span,
            ))
        }
    };
    match raw.trim().trim_matches('\'').to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" | "quorum" => Ok("quorum"),
        "0" | "false" | "off" | "no" | "local" => Ok("local"),
        "current_replica" => Ok("current_replica"),
        other => Err(ClickHouseError::at(
            BAD_ARGUMENTS,
            format!("unknown select_sequential_consistency {other}"),
            span,
        )),
    }
}

fn validate_settings(
    settings: &[Setting],
    is_ddl: bool,
) -> Result<(u32, BTreeMap<String, String>), ClickHouseError> {
    let mut index_granularity = 8192u32;
    let mut map = BTreeMap::new();
    for setting in settings {
        match setting.name.name.to_ascii_uppercase().as_str() {
            "INDEX_GRANULARITY" => {
                let Literal::Integer(value) = setting.value else {
                    return Err(ClickHouseError::bad_arguments(
                        format!("setting {} must be an integer", setting.name.name),
                        setting.span,
                    ));
                };
                if !(1..=1_048_576).contains(&value) {
                    return Err(ClickHouseError::bad_arguments(
                        format!("setting index_granularity {} is out of range", value),
                        setting.span,
                    ));
                }
                index_granularity = value as u32;
                map.insert("index_granularity".into(), value.to_string());
            }
            "TTL_TIMEZONE" if is_ddl => {
                let Literal::String(value) = &setting.value else {
                    return Err(ClickHouseError::bad_arguments(
                        "ttl_timezone must be a string",
                        setting.span,
                    ));
                };
                let timezone = normalize_timezone(value, setting.span)?;
                map.insert("ttl_timezone".into(), timezone);
            }
            // `025` W7 `T219`: an explicit per-table encryption opt-in. Only
            // `0`/`1` are accepted; any other value is `36` naming the key, and
            // the flag is stored as `settings["encrypted"]`.
            "SPACESTORAGE_ENCRYPTED" if is_ddl => {
                let Literal::Integer(value) = setting.value else {
                    return Err(ClickHouseError::bad_arguments(
                        "spacestorage_encrypted must be an integer (0 or 1)",
                        setting.span,
                    ));
                };
                if !(0..=1).contains(&value) {
                    return Err(ClickHouseError::bad_arguments(
                        format!("spacestorage_encrypted {value} is out of range (0 or 1)"),
                        setting.span,
                    ));
                }
                if value == 1 {
                    map.insert("encrypted".into(), "1".into());
                }
            }
            "SPACESTORAGE_READ_CONSISTENCY" if !is_ddl => {
                let Literal::String(value) = &setting.value else {
                    return Err(ClickHouseError::bad_arguments(
                        "spacestorage_read_consistency must be a string",
                        setting.span,
                    ));
                };
                if !matches!(value.as_str(), "local" | "quorum" | "current_replica") {
                    return Err(ClickHouseError::bad_arguments(
                        format!("unknown read consistency {value}"),
                        setting.span,
                    ));
                }
                map.insert("spacestorage_read_consistency".into(), value.clone());
            }
            // `T234`: the ClickHouse spelling is an alias for
            // `spacestorage_read_consistency = 'quorum'` (numeric/boolean and
            // string forms). An unrecognised value stays `36`.
            "SELECT_SEQUENTIAL_CONSISTENCY" if !is_ddl => {
                let consistency = sequential_consistency(&setting.value, setting.span)?;
                // The product spelling wins if the client supplied both.
                map.entry("spacestorage_read_consistency".into())
                    .or_insert_with(|| consistency.to_string());
            }
            // `FR-CH-148`: the bounded wait a `quorum` read spends before it is
            // refused `159`. Never a downgrade; the value is a positive number of
            // milliseconds.
            "SPACESTORAGE_READ_CONSISTENCY_TIMEOUT_MS" if !is_ddl => {
                let Literal::Integer(value) = setting.value else {
                    return Err(ClickHouseError::bad_arguments(
                        "spacestorage_read_consistency_timeout_ms must be an integer",
                        setting.span,
                    ));
                };
                if !(1..=86_400_000).contains(&value) {
                    return Err(ClickHouseError::bad_arguments(
                        format!(
                            "spacestorage_read_consistency_timeout_ms {value} is out of range"
                        ),
                        setting.span,
                    ));
                }
                map.insert(
                    "spacestorage_read_consistency_timeout_ms".into(),
                    value.to_string(),
                );
            }
            // `FR-CH-240/256`: the documented result-row cap. A negative or
            // over-`u64::MAX` value is refused by name, never clamped; `0` means
            // unbounded and is documented as such.
            "SPACESTORAGE_MAX_RESULT_ROWS" if !is_ddl => {
                let Literal::Integer(value) = setting.value else {
                    return Err(ClickHouseError::bad_arguments(
                        "spacestorage_max_result_rows must be an integer",
                        setting.span,
                    ));
                };
                if !(0..=u64::MAX as i128).contains(&value) {
                    return Err(ClickHouseError::bad_arguments(
                        format!("setting spacestorage_max_result_rows {value} is out of range"),
                        setting.span,
                    ));
                }
                map.insert(
                    "spacestorage_max_result_rows".into(),
                    (value as u64).to_string(),
                );
            }
            // `FR-CH-031`: the cost-based join reorder switch. Only `0`/`1` are
            // accepted; any other value is `36` naming the key, never a clamp.
            "SPACESTORAGE_OPTIMIZE_JOIN_ORDER" if !is_ddl => {
                let Literal::Integer(value) = setting.value else {
                    return Err(ClickHouseError::bad_arguments(
                        "spacestorage_optimize_join_order must be an integer",
                        setting.span,
                    ));
                };
                if !(0..=1).contains(&value) {
                    return Err(ClickHouseError::bad_arguments(
                        format!("setting spacestorage_optimize_join_order {value} is out of range"),
                        setting.span,
                    ));
                }
                map.insert(
                    "spacestorage_optimize_join_order".into(),
                    value.to_string(),
                );
            }
            // `FR-CH-256`: the documented concurrency and memory limits are
            // real admission limits, so a bad value is `36`, never clamped.
            "SPACESTORAGE_MAX_CONCURRENT_QUERIES" if !is_ddl => {
                let Literal::Integer(value) = setting.value else {
                    return Err(ClickHouseError::bad_arguments(
                        "spacestorage_max_concurrent_queries must be an integer",
                        setting.span,
                    ));
                };
                if !(0..=u32::MAX as i128).contains(&value) {
                    return Err(ClickHouseError::bad_arguments(
                        format!("setting spacestorage_max_concurrent_queries {value} is out of range"),
                        setting.span,
                    ));
                }
                map.insert(
                    "spacestorage_max_concurrent_queries".into(),
                    value.to_string(),
                );
            }
            "SPACESTORAGE_MAX_CONCURRENT_QUERIES_PER_NAMESPACE" if !is_ddl => {
                let Literal::Integer(value) = setting.value else {
                    return Err(ClickHouseError::bad_arguments(
                        "spacestorage_max_concurrent_queries_per_namespace must be an integer",
                        setting.span,
                    ));
                };
                if !(0..=u32::MAX as i128).contains(&value) {
                    return Err(ClickHouseError::bad_arguments(
                        format!(
                            "setting spacestorage_max_concurrent_queries_per_namespace {value} is out of range"
                        ),
                        setting.span,
                    ));
                }
                map.insert(
                    "spacestorage_max_concurrent_queries_per_namespace".into(),
                    value.to_string(),
                );
            }
            "SPACESTORAGE_MAX_MEMORY_BYTES" if !is_ddl => {
                let Literal::Integer(value) = setting.value else {
                    return Err(ClickHouseError::bad_arguments(
                        "spacestorage_max_memory_bytes must be an integer",
                        setting.span,
                    ));
                };
                if !(0..=u64::MAX as i128).contains(&value) {
                    return Err(ClickHouseError::bad_arguments(
                        format!("setting spacestorage_max_memory_bytes {value} is out of range"),
                        setting.span,
                    ));
                }
                map.insert(
                    "spacestorage_max_memory_bytes".into(),
                    (value as u64).to_string(),
                );
            }
            // `FR-CH-127/129/130/131`: the distributed coordinator settings.
            // The value is checked against the one documented spec so the `SET`
            // path and the executor never disagree about an accepted range.
            "SPACESTORAGE_INSERT_QUORUM"
            | "SPACESTORAGE_SKIP_UNAVAILABLE_SHARDS"
            | "SPACESTORAGE_MAX_UNAVAILABLE_SHARDS"
            | "SPACESTORAGE_DISTRIBUTED_SHARD_TIMEOUT_MS"
            | "SPACESTORAGE_DISTRIBUTED_READ_RETRIES"
                if !is_ddl =>
            {
                let Literal::Integer(value) = setting.value else {
                    return Err(ClickHouseError::bad_arguments(
                        format!("setting {} must be an integer", setting.name.name),
                        setting.span,
                    ));
                };
                let name = setting.name.name.to_ascii_lowercase();
                let canonical =
                    spacestorage_query::clickhouse_settings::validate(&name, &value.to_string())
                        .ok_or_else(|| {
                            ClickHouseError::bad_arguments(
                                format!("setting {name} {value} is out of range"),
                                setting.span,
                            )
                        })?;
                map.insert(name, canonical);
            }
            other => {
                return Err(ClickHouseError::bad_arguments(
                    format!("setting {other} is not supported"),
                    setting.span,
                ));
            }
        }
    }
    let _ = is_ddl;
    Ok((index_granularity, map))
}

fn collect_columns(expr: &BoundExpr, set: &mut BTreeSet<u16>) {
    match expr {
        BoundExpr::Column(ordinal) => {
            set.insert(*ordinal);
        }
        BoundExpr::Literal(_) => {}
        BoundExpr::Unary { expr, .. } => collect_columns(expr, set),
        BoundExpr::Cast { expr, .. } => collect_columns(expr, set),
        BoundExpr::Call { args, .. } => {
            for arg in args {
                collect_columns(arg, set);
            }
        }
        BoundExpr::Binary { left, right, .. } => {
            collect_columns(left, set);
            collect_columns(right, set);
        }
        BoundExpr::Between {
            expr, low, high, ..
        } => {
            collect_columns(expr, set);
            collect_columns(low, set);
            collect_columns(high, set);
        }
        BoundExpr::InList { expr, list, .. } => {
            collect_columns(expr, set);
            for item in list {
                collect_columns(item, set);
            }
        }
        BoundExpr::AggregateRef(_) | BoundExpr::GroupKey(_) | BoundExpr::WindowRef(_) => {}
        BoundExpr::ScalarSubquery(_) | BoundExpr::Exists { .. } => {}
    }
}

fn literal_text(literal: &Literal) -> String {
    match literal {
        Literal::Integer(value) => value.to_string(),
        Literal::Float(value) => value.to_string(),
        Literal::String(value) => value.clone(),
        Literal::Date(value) => value.to_string(),
        Literal::DateTime(value) => value.to_string(),
        Literal::Null => "NULL".into(),
        Literal::Array(items) => format!(
            "[{}]",
            items.iter().map(literal_text).collect::<Vec<_>>().join(",")
        ),
        Literal::Tuple(items) => format!(
            "({})",
            items.iter().map(literal_text).collect::<Vec<_>>().join(",")
        ),
        Literal::Map(pairs) => format!(
            "{{{}}}",
            pairs
                .iter()
                .map(|(key, value)| format!("{}:{}", literal_text(key), literal_text(value)))
                .collect::<Vec<_>>()
                .join(",")
        ),
    }
}

fn descriptor_table(columns: &[ColumnDef]) -> ColumnarTableInfo {
    ColumnarTableInfo {
        table_id: uuid::Uuid::nil(),
        namespace: String::new(),
        database: String::new(),
        name: String::new(),
        engine: "MergeTree".into(),
        columns: columns.to_vec(),
        order_by: Vec::new(),
        primary_key: Vec::new(),
        partition_by: PartitionSpec::None,
        schema_version: 1,
        index_granularity: 8192,
        settings: BTreeMap::new(),
        create_query: String::new(),
        sample_by: None,
        source: TableSource::User {
            database: String::new(),
            table: String::new(),
        },
    }
}

/// Parse `YYYY-MM-DD` into days since the epoch.
pub(crate) fn parse_date(value: &str, span: Span) -> Result<i32, ClickHouseError> {
    let mut parts = value.split('-');
    let year: i32 = parts
        .next()
        .and_then(|part| part.parse().ok())
        .ok_or_else(|| ClickHouseError::bad_arguments(format!("invalid date {value}"), span))?;
    let month: u32 = parts
        .next()
        .and_then(|part| part.parse().ok())
        .ok_or_else(|| ClickHouseError::bad_arguments(format!("invalid date {value}"), span))?;
    let day: u32 = parts
        .next()
        .and_then(|part| part.parse().ok())
        .ok_or_else(|| ClickHouseError::bad_arguments(format!("invalid date {value}"), span))?;
    if parts.next().is_some()
        || !(1..=12).contains(&month)
        || day == 0
        || day > days_in_month(year, month)
    {
        return Err(ClickHouseError::bad_arguments(
            format!("invalid date {value}"),
            span,
        ));
    }
    Ok(days_from_civil(year, month, day) as i32)
}

pub(crate) fn parse_datetime(value: &str, span: Span) -> Result<i64, ClickHouseError> {
    if value.contains('.') {
        return Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            "fractional seconds are not implemented",
            span,
        ));
    }
    let (date, time) = value.split_once(' ').ok_or_else(|| {
        ClickHouseError::bad_arguments(format!("invalid datetime {value}"), span)
    })?;
    let days = parse_date(date, span)? as i64;
    let mut parts = time.split(':');
    let hour: i64 = parts
        .next()
        .and_then(|part| part.parse().ok())
        .ok_or_else(|| ClickHouseError::bad_arguments(format!("invalid datetime {value}"), span))?;
    let minute: i64 = parts
        .next()
        .and_then(|part| part.parse().ok())
        .ok_or_else(|| ClickHouseError::bad_arguments(format!("invalid datetime {value}"), span))?;
    let second: i64 = parts
        .next()
        .and_then(|part| part.parse().ok())
        .ok_or_else(|| ClickHouseError::bad_arguments(format!("invalid datetime {value}"), span))?;
    if parts.next().is_some() || hour > 23 || minute > 59 || second > 59 {
        return Err(ClickHouseError::bad_arguments(
            format!("invalid datetime {value}"),
            span,
        ));
    }
    Ok(days * 86_400 + hour * 3600 + minute * 60 + second)
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap(year) => 29,
        2 => 28,
        _ => 0,
    }
}

fn is_leap(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let year = year as i64 - i64::from(month <= 2);
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let month = month as i64;
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}
