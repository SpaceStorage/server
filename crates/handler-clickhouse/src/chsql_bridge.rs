//! `SessionState ↔ chsql ↔ ColumnarOps` (`025` T120/T121).
//!
//! The handler never parses, types, plans or executes SQL in this module: it
//! calls the one front end (`chsql::parse` → `sema::bind` → `lower::lower`), the
//! one planner (`PlannerEngine`) and the one columnar seam (`ColumnarOps`). A
//! statement is planned exactly once; the transport only encodes the typed
//! result. Descriptor lookup goes through [`ColumnarOps::table_info`], never the
//! storage crate.

use spacestorage_chsql::{sema, ClickHouseError};
use spacestorage_query::capability::ColumnarOps;
use spacestorage_query::columnar_ir::{
    ColumnDef, ColumnarTableInfo, OutputFormat, PartitionSpec, TableSource,
};
use spacestorage_query::relational::RelationalPlan;
use spacestorage_query::{CancelToken, ExecError, QueryOptions};
use std::cell::RefCell;
use std::collections::BTreeMap;
use uuid::Uuid;

use crate::dispatch::{ClickHouseReply, SessionState, WireException};

/// Why a statement could not be planned for the columnar engine.
enum PlanFailure {
    /// The front end refused with the documented ClickHouse code.
    Ch(ClickHouseError),
    /// Descriptor/catalog lookup failed; already a wire exception.
    Wire(WireException),
}

impl From<ClickHouseError> for PlanFailure {
    fn from(error: ClickHouseError) -> Self {
        Self::Ch(error)
    }
}

/// What the transport needs after planning: the IR, the requested format and
/// whether the statement produces rows.
struct Planned {
    plan: RelationalPlan,
    format: Option<OutputFormat>,
    produces_rows: bool,
    /// `T173`: a later `INSERT … FORMAT` block failed to decode. The rows of
    /// the complete earlier blocks still execute (durable prefix); this
    /// exception is returned only after they are durable.
    failure: Option<WireException>,
}

/// Execute one ClickHouse statement through the shared columnar engine.
///
/// `default_format` is the HTTP `default_format`/query preference; the statement
/// `FORMAT` wins when present. The native transport always asks for `Native`.
pub async fn execute(
    session: &mut SessionState,
    sql: &str,
    default_format: Option<OutputFormat>,
    payload: Option<&[u8]>,
) -> ClickHouseReply {
    let Some(columnar) = session.columnar.clone() else {
        return exception(
            48,
            "NOT_IMPLEMENTED",
            "the columnar engine is not wired into this handler",
        );
    };

    let planned = match spacestorage_chsql::parse(sql) {
        Ok(mut parsed) => {
            // `FR-CH-021`: `{name:Type}` is a typed substitution before name
            // resolution. A missing value is `36`, a value outside the declared
            // type is `53`; the binder never sees an unresolved parameter.
            if let Err(error) = spacestorage_chsql::params::resolve(&mut parsed, &session.parameters)
            {
                return exception_from_ch(&error);
            }
            // `FR-CH-019`: `SET` mutates the session and executes nothing.
            if let spacestorage_chsql::ast::StatementKind::Set { settings, .. } = &parsed.node {
                return match sema::bind_set(settings) {
                    Ok(values) => {
                        session.settings.extend(values);
                        ClickHouseReply::Ok
                    }
                    Err(error) => exception_from_ch(&error),
                };
            }
            match plan(session, columnar.as_ref(), parsed, payload) {
                Ok(planned) => planned,
                Err(PlanFailure::Ch(error)) => return exception_from_ch(&error),
                Err(PlanFailure::Wire(error)) => return ClickHouseReply::Exception(error),
            }
        }
        Err(error) => return exception_from_ch(&error),
    };

    let namespace = session.namespace.clone();
    let principal = session.principal.clone().unwrap_or_else(|| "demo".into());
    let mut options = QueryOptions::default();
    options.principal = Some(principal.clone());
    options.query_text = Some(sql.to_string());
    let cancel = session.cancel.clone();
    let format = planned.format.or(default_format);

    let outcome = session
        .planner_mut()
        .execute_relational_typed(
            &namespace,
            &principal,
            "clickhouse",
            planned.plan,
            options,
            cancel,
            format,
        )
        .await;

    match outcome {
        Ok(result) if planned.produces_rows => ClickHouseReply::Columnar {
            result,
            // The native transport ignores this and writes Native blocks.
            format: format.unwrap_or(OutputFormat::Native),
        },
        Ok(_) => match planned.failure {
            Some(failure) => ClickHouseReply::Exception(failure),
            None => ClickHouseReply::Ok,
        },
        Err(error) => exception_from_exec(&error),
    }
}

/// Parse → bind → lower, exactly once, resolving the descriptor via the engine.
fn plan(
    session: &SessionState,
    columnar: &dyn ColumnarOps,
    parsed: spacestorage_chsql::ast::Statement<spacestorage_chsql::ast::StatementKind>,
    payload: Option<&[u8]>,
) -> Result<Planned, PlanFailure> {
    let namespace = session.namespace.clone();

    let (database, _table) = target_of(&parsed, &namespace);
    // `system` is a virtual database, not a tenant: its rows are assembled from
    // the session's own namespace and filtered per tenant (`FR-CH-231/234`).
    // Authorizing the literal name `system` would make every `system.*` read a
    // tenant's `497`, so the addressed namespace is the session's own.
    let addressed = if database == "system" {
        namespace.as_str()
    } else {
        database.as_str()
    };
    // `T249`: authorization precedes descriptor lookup, so a foreign-tenant
    // name is `497` and never reveals whether the object exists.
    let write = matches!(
        &parsed.node,
        spacestorage_chsql::ast::StatementKind::Insert(_)
            | spacestorage_chsql::ast::StatementKind::CreateTable(_)
            | spacestorage_chsql::ast::StatementKind::CreateView(_)
            | spacestorage_chsql::ast::StatementKind::CreateMaterializedView(_)
            | spacestorage_chsql::ast::StatementKind::CreateDictionary(_)
            | spacestorage_chsql::ast::StatementKind::ReloadDictionary(_)
            | spacestorage_chsql::ast::StatementKind::DropTable(_)
            | spacestorage_chsql::ast::StatementKind::TruncateTable(_)
            | spacestorage_chsql::ast::StatementKind::AlterTable(_)
            | spacestorage_chsql::ast::StatementKind::RenameTable { .. }
            | spacestorage_chsql::ast::StatementKind::ExchangeTables { .. }
    );
    let constant_select = matches!(
        &parsed.node,
        spacestorage_chsql::ast::StatementKind::Select(select)
            if matches!(select.from, spacestorage_chsql::ast::FromSource::None)
    );
    if constant_select {
        session
            .authorize_constant_select(addressed)
            .map_err(PlanFailure::Wire)?;
    } else {
        session
            .authorize_columnar(addressed, write)
            .map_err(PlanFailure::Wire)?;
    }
    let produces_rows = match &parsed.node {
        spacestorage_chsql::ast::StatementKind::Select(_) => true,
        spacestorage_chsql::ast::StatementKind::Explain { statement, .. } => matches!(
            statement.node,
            spacestorage_chsql::ast::StatementKind::Select(_)
        ),
        spacestorage_chsql::ast::StatementKind::DescribeTable { .. }
        | spacestorage_chsql::ast::StatementKind::ShowTables { .. }
        | spacestorage_chsql::ast::StatementKind::ShowCreateTable { .. }
        | spacestorage_chsql::ast::StatementKind::ShowColumns { .. }
        | spacestorage_chsql::ast::StatementKind::ShowDatabases { .. }
        | spacestorage_chsql::ast::StatementKind::ShowSettings { .. }
        | spacestorage_chsql::ast::StatementKind::ExistsTable { .. }
        | spacestorage_chsql::ast::StatementKind::ExistsDatabase { .. } => true,
        _ => false,
    };

    // `T147`/`T148`/`T150`: a statement may read several tables (join, set
    // operation, subquery, CTE). The resolver looks each one up through the same
    // `ColumnarOps::table_info` seam and caches by `(database, table)`, so a
    // single-table statement still performs exactly one descriptor lookup.
    let resolver = CatalogResolver::new(session, columnar);
    let input_format = insert_input_format(&parsed);
    let mut bound = sema::bind_with(&parsed, &resolver, &namespace, &database)?;
    validate_read_consistency(&bound)?;
    let failure = decode_insert_payload(&mut bound, input_format, payload)?;
    let format = bound.format.map(output_format);
    let mut plan = spacestorage_chsql::lower::lower(bound);
    apply_session_settings(session, &mut plan);
    apply_on_cluster(&parsed, &mut plan);
    Ok(Planned {
        plan,
        format,
        produces_rows,
        failure,
    })
}

/// `FR-CH-020/135`: carry `ON CLUSTER` from the parsed statement onto the
/// lowered DDL node. The binder/lowering do not evaluate the cluster; the
/// executor resolves it against the live control-plane topology, so a handler
/// never builds a per-host loop or a SQL string per shard.
fn apply_on_cluster(
    parsed: &spacestorage_chsql::ast::Statement<spacestorage_chsql::ast::StatementKind>,
    plan: &mut RelationalPlan,
) {
    use spacestorage_chsql::ast::StatementKind;
    let cluster = match &parsed.node {
        StatementKind::CreateTable(create) => create.on_cluster.as_ref(),
        StatementKind::CreateView(create) => create.on_cluster.as_ref(),
        StatementKind::CreateMaterializedView(create) => create.on_cluster.as_ref(),
        StatementKind::DropTable(drop) => drop.on_cluster.as_ref(),
        StatementKind::TruncateTable(truncate) => truncate.on_cluster.as_ref(),
        StatementKind::AlterTable(alter) => alter.on_cluster.as_ref(),
        StatementKind::RenameTable { on_cluster, .. } => on_cluster.as_ref(),
        StatementKind::ExchangeTables { on_cluster, .. } => on_cluster.as_ref(),
        _ => None,
    };
    let Some(cluster) = cluster else {
        return;
    };
    if let spacestorage_query::relational::RelationalNode::Ddl(ddl) = &mut plan.root {
        ddl.on_cluster = Some(cluster.name.clone());
    }
}

/// The `FORMAT` of a top-level `INSERT … FORMAT` statement, if any.
fn insert_input_format(
    parsed: &spacestorage_chsql::ast::Statement<spacestorage_chsql::ast::StatementKind>,
) -> Option<spacestorage_chsql::ast::Format> {
    use spacestorage_chsql::ast::{InsertSource, StatementKind};
    match &parsed.node {
        StatementKind::Insert(insert) => match &insert.source {
            InsertSource::Format { format } => Some(*format),
            _ => None,
        },
        _ => None,
    }
}

/// `T173`: decode the transport payload of `INSERT … FORMAT <name>` into the
/// typed row set the binder left empty. The format is refused by name before
/// the payload is touched; a bad row in a later block keeps the earlier blocks
/// and becomes the `27` exception returned after they are durable.
fn decode_insert_payload(
    bound: &mut sema::BoundStatement,
    input_format: Option<spacestorage_chsql::ast::Format>,
    payload: Option<&[u8]>,
) -> Result<Option<WireException>, ClickHouseError> {
    let Some(format) = input_format else {
        return Ok(None);
    };
    let kind = spacestorage_columnar::format::FormatKind::from_output(output_format(format));
    let columns: Vec<u16> = match &bound.kind {
        sema::BoundKind::Insert { columns, .. } => columns.clone(),
        _ => Vec::new(),
    };
    let metas: Vec<spacestorage_query::capability::ColumnMeta> = columns
        .iter()
        .map(|ordinal| {
            let column = bound
                .table
                .columns
                .iter()
                .find(|column| column.ordinal == *ordinal)
                .ok_or_else(|| {
                    ClickHouseError::new(47, format!("unknown column ordinal {ordinal}"))
                })?;
            Ok(spacestorage_query::capability::ColumnMeta {
                name: column.name.clone(),
                domain: column.domain.clone(),
                nullable: column.nullable,
            })
        })
        .collect::<Result<_, ClickHouseError>>()?;
    let block_rows = usize::try_from(bound.table.index_granularity)
        .unwrap_or(1)
        .max(1);
    let decoded = spacestorage_columnar::format::decode_insert(
        kind,
        payload.unwrap_or(&[]),
        &metas,
        block_rows,
    )
    .map_err(|error| ClickHouseError::new(u32::from(error.code()), error.to_string()))?;
    let rows: Vec<Vec<sema::BoundExpr>> = decoded
        .blocks
        .into_iter()
        .flatten()
        .map(|row| row.into_iter().map(sema::BoundExpr::Literal).collect())
        .collect();
    if let sema::BoundKind::Insert { values, .. } = &mut bound.kind {
        *values = Some(rows);
    }
    Ok(decoded.failure.map(|failure| {
        WireException::new(
            u32::from(failure.code()),
            "CANNOT_PARSE_INPUT_ASSERTION_FAILED",
            failure.text(),
        )
    }))
}

/// `FR-CH-019`: session settings apply first, a statement `SETTINGS` value wins,
/// and the HTTP connection-level consistency is the lowest-precedence default.
/// The merged map is what `system.settings` reports and what the executor
/// enforces (`spacestorage_max_result_rows`).
fn apply_session_settings(
    session: &SessionState,
    plan: &mut RelationalPlan,
) {
    use spacestorage_query::clickhouse_settings::{self, READ_CONSISTENCY};
    let statement = plan.settings.clone();
    let mut effective = session.settings.clone();
    effective.extend(statement.iter().map(|(k, v)| (k.clone(), v.clone())));

    let default_consistency = clickhouse_settings::spec(READ_CONSISTENCY)
        .map(|spec| spec.default.text())
        .unwrap_or_else(|| "local".to_string());
    let explicit = statement.get(READ_CONSISTENCY).cloned().or_else(|| {
        session
            .settings
            .get(READ_CONSISTENCY)
            .filter(|value| value.as_str() != default_consistency)
            .cloned()
    });
    let connection = session.read_consistency.map(|consistency| match consistency {
        spacestorage_query::columnar_ir::ReadConsistency::Local => "local",
        spacestorage_query::columnar_ir::ReadConsistency::Quorum => "quorum",
        spacestorage_query::columnar_ir::ReadConsistency::CurrentReplica => "current_replica",
    }.to_string());
    let consistency = explicit.or(connection).unwrap_or_else(|| "local".to_string());
    effective.insert(READ_CONSISTENCY.into(), consistency.clone());
    plan.read_consistency = match consistency.as_str() {
        "quorum" => spacestorage_query::columnar_ir::ReadConsistency::Quorum,
        "current_replica" => spacestorage_query::columnar_ir::ReadConsistency::CurrentReplica,
        _ => spacestorage_query::columnar_ir::ReadConsistency::Local,
    };
    plan.settings = effective;
}

/// Resolves every table a statement names, through `ColumnarOps::table_info`,
/// with a per-statement cache so the same descriptor is looked up once.
struct CatalogResolver<'a> {
    session: &'a SessionState,
    columnar: &'a dyn ColumnarOps,
    namespace: &'a str,
    cache: RefCell<BTreeMap<(String, String), ColumnarTableInfo>>,
}

impl<'a> CatalogResolver<'a> {
    fn new(session: &'a SessionState, columnar: &'a dyn ColumnarOps) -> Self {
        Self {
            session,
            columnar,
            namespace: &session.namespace,
            cache: RefCell::new(BTreeMap::new()),
        }
    }
}

impl sema::TableResolver for CatalogResolver<'_> {
    fn resolve(&self, database: &str, table: &str) -> Result<ColumnarTableInfo, ClickHouseError> {
        let key = (database.to_string(), table.to_string());
        if let Some(descriptor) = self.cache.borrow().get(&key) {
            return Ok(descriptor.clone());
        }
        let descriptor = self
            .columnar
            .table_info(self.namespace, Some(database), table)
            .map_err(|error| ch_from_exec(&error))?;
        self.cache.borrow_mut().insert(key, descriptor.clone());
        Ok(descriptor)
    }

    fn list_tables(&self) -> Result<Vec<ColumnarTableInfo>, ClickHouseError> {
        self.columnar
            .list_tables(self.namespace)
            .map_err(|error| ch_from_exec(&error))
    }

    fn resolve_dictionary(
        &self,
        database: &str,
        table: &str,
    ) -> Result<ColumnarTableInfo, ClickHouseError> {
        // `025` W5 `FR-CH-159/162`: a dictionary is a catalog object, but a
        // `dictGet` must never accept a plain table and then serve its rows as
        // dictionary contents. A non-dictionary refuses `48` by name.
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
        self.session.principal.as_deref()
    }

    fn principal_exists(&self, principal: &str) -> bool {
        match self.session.auth.as_ref() {
            // The demo path has no identity store; the documented behaviour
            // trusts a declared definer.
            None => true,
            Some(auth) => {
                auth.is_cluster_admin(principal)
                    || auth
                        .principals()
                        .get(principal)
                        .map(|record| record.enabled)
                        .unwrap_or(false)
            }
        }
    }

    fn authorize_read_as(
        &self,
        principal: Option<&str>,
        database: &str,
        table: &str,
        write: bool,
    ) -> Result<(), ClickHouseError> {
        let _ = table;
        // `system` is a virtual database: every row a system table returns was
        // already filtered to the session's namespace by the engine
        // (`FR-CH-231/234`). Authorizing the literal name would make a tenant's
        // own `system.*` read a `497`, so it authorizes against that namespace.
        let addressed = if database == "system" {
            self.namespace
        } else {
            database
        };
        self.session
            .authorize_columnar_as(principal, addressed, write)
            .map_err(|error| ClickHouseError::new(error.code, error.message))
    }

    fn resolve_cluster(&self, cluster: &str) -> Result<(), ClickHouseError> {
        // `025` W4 (`FR-CH-101`): a `Distributed` CREATE resolves the cluster
        // through the node's live topology. A node without a topology wired
        // refuses `36` by name instead of accepting a hardcoded shard list.
        self.columnar
            .cluster_topology(cluster)
            .map(|_| ())
            .map_err(|error| ch_from_exec(&error))
    }

    fn replication_target(
        &self,
        path: &str,
        replica: &str,
        database: &str,
        table: &str,
    ) -> Result<spacestorage_query::distributed::ReplicationTarget, ClickHouseError> {
        // `025` W4 `FR-CH-104/154`: the declaration is validated against the
        // live control-plane replication groups and membership. The code/name
        // embedded by the control plane survives to the wire unchanged.
        self.columnar
            .replication_plan(path, replica, database, table)
            .map_err(|error| ch_from_exec(&error))
    }
}

/// Map a catalog/exec failure back into the front-end vocabulary so a missing
/// table stays `60` rather than collapsing to `1000`.
fn ch_from_exec(error: &ExecError) -> ClickHouseError {
    if let ExecError::Msg(message) = error {
        if let Some(exception) = parse_embedded_code(message) {
            return ClickHouseError::new(exception.code, message.clone());
        }
    }
    ClickHouseError::new(1000, error.to_string())
}

/// The database and table a statement addresses. Qualified names win; otherwise
/// the session namespace is the database.
fn target_of(
    parsed: &spacestorage_chsql::ast::Statement<spacestorage_chsql::ast::StatementKind>,
    namespace: &str,
) -> (String, String) {
    use spacestorage_chsql::ast::{FromSource, QualifiedName, StatementKind};

    fn name_of(name: &QualifiedName, namespace: &str) -> (String, String) {
        (
            name.database().unwrap_or(namespace).to_string(),
            name.table().to_string(),
        )
    }

    fn from_of(source: &FromSource, namespace: &str) -> (String, String) {
        match source {
            FromSource::Table { name, .. } => name_of(name, namespace),
            FromSource::Subquery { query, .. } => from_of(&query.from, namespace),
            FromSource::TableFunction { .. } => (namespace.to_string(), String::new()),
            FromSource::None => (namespace.to_string(), String::new()),
        }
    }

    match &parsed.node {
        StatementKind::CreateTable(create) => name_of(&create.name, namespace),
        StatementKind::CreateView(create) => name_of(&create.name, namespace),
        StatementKind::CreateMaterializedView(create) => name_of(&create.name, namespace),
        StatementKind::CreateDictionary(create) => name_of(&create.name, namespace),
        StatementKind::ReloadDictionary(reload) => name_of(&reload.name, namespace),
        StatementKind::CreateIndex(create) => name_of(&create.table, namespace),
        StatementKind::DropTable(drop) => name_of(&drop.name, namespace),
        StatementKind::TruncateTable(truncate) => name_of(&truncate.name, namespace),
        StatementKind::AlterTable(alter) => name_of(&alter.name, namespace),
        StatementKind::RenameTable { pairs, .. } => pairs
            .first()
            .map(|pair| name_of(&pair.from, namespace))
            .unwrap_or_else(|| (namespace.to_string(), String::new())),
        StatementKind::ExchangeTables { first, .. } => name_of(first, namespace),
        StatementKind::Insert(insert) => name_of(&insert.table, namespace),
        StatementKind::Select(select) => from_of(&select.from, namespace),
        StatementKind::Explain { statement, .. } => target_of(statement, namespace),
        StatementKind::DescribeTable { name, .. }
        | StatementKind::ShowCreateTable { name, .. }
        | StatementKind::ShowColumns { name, .. }
        | StatementKind::ExistsTable { name, .. } => name_of(name, namespace),
        StatementKind::ShowTables { database, .. } => (
            database
                .as_ref()
                .map(|db| db.name.clone())
                .unwrap_or_else(|| namespace.to_string()),
            String::new(),
        ),
        StatementKind::ExistsDatabase { database, .. } => (database.name.clone(), String::new()),
        StatementKind::ShowDatabases { .. }
        | StatementKind::ShowSettings { .. }
        | StatementKind::ShowProcesslist { .. }
        | StatementKind::Set { .. } => (namespace.to_string(), String::new()),
    }
}

fn stub(namespace: &str, database: &str, table: &str) -> ColumnarTableInfo {
    ColumnarTableInfo {
        table_id: Uuid::nil(),
        namespace: namespace.to_string(),
        database: database.to_string(),
        name: table.to_string(),
        engine: "MergeTree".into(),
        columns: Vec::<ColumnDef>::new(),
        order_by: Vec::new(),
        primary_key: Vec::new(),
        partition_by: PartitionSpec::None,
        schema_version: 1,
        index_granularity: 8192,
        settings: Default::default(),
        create_query: String::new(),
        sample_by: None,
        source: TableSource::User {
            database: database.to_string(),
            table: table.to_string(),
        },
    }
}

fn output_format(format: spacestorage_chsql::ast::Format) -> OutputFormat {
    match format {
        spacestorage_chsql::ast::Format::Native => OutputFormat::Native,
        spacestorage_chsql::ast::Format::RowBinary => OutputFormat::RowBinary,
        spacestorage_chsql::ast::Format::Csv => OutputFormat::Csv,
        spacestorage_chsql::ast::Format::Tsv => OutputFormat::Tsv,
        spacestorage_chsql::ast::Format::JsonEachRow => OutputFormat::JsonEachRow,
        spacestorage_chsql::ast::Format::Xml => OutputFormat::Xml,
        spacestorage_chsql::ast::Format::MsgPack => OutputFormat::MsgPack,
        spacestorage_chsql::ast::Format::Parquet => OutputFormat::Parquet,
        spacestorage_chsql::ast::Format::Orc => OutputFormat::Orc,
        spacestorage_chsql::ast::Format::Arrow => OutputFormat::Arrow,
        spacestorage_chsql::ast::Format::Avro => OutputFormat::Avro,
        spacestorage_chsql::ast::Format::Protobuf => OutputFormat::Protobuf,
    }
}

/// T128: validate the statement-scoped read consistency before execution. The
/// front end already refuses an unknown value `36`; this is the second gate and
/// the place a `quorum` request that cannot be met becomes `159`, never a silent
/// downgrade.
fn validate_read_consistency(
    bound: &sema::BoundStatement,
) -> Result<(), PlanFailure> {
    let settings = match &bound.kind {
        sema::BoundKind::Select(select) => &select.settings,
        _ => return Ok(()),
    };
    let Some(value) = settings.get("spacestorage_read_consistency") else {
        return Ok(());
    };
    match value.as_str() {
        // W1 has one replica per table; `quorum` is the durable local replica and
        // `current_replica` is identical to `local` (`contracts/wire-refusals.md` §5.4).
        "local" | "quorum" | "current_replica" => Ok(()),
        other => Err(PlanFailure::Wire(WireException::new(
            36,
            "BAD_ARGUMENTS",
            format!("unknown read consistency {other}"),
        ))),
    }
}

fn exception(code: u32, name: &str, message: impl Into<String>) -> ClickHouseReply {
    ClickHouseReply::Exception(WireException::new(code, name, message))
}

fn exception_from_ch(error: &ClickHouseError) -> ClickHouseReply {
    ClickHouseReply::Exception(WireException::new(
        error.code,
        error.name,
        error.message.clone(),
    ))
}

fn exception_from_exec(error: &ExecError) -> ClickHouseReply {
    ClickHouseReply::Exception(exception_from_exec_owned(error))
}

/// Map a planner/executor failure to the one wire exception. The columnar
/// engine carries its ClickHouse code and name in the `ExecError::Msg` text, so
/// `60`/`36`/`53`/`241` keep their identity instead of collapsing to `1000`.
fn exception_from_exec_owned(error: &ExecError) -> WireException {
    if let ExecError::Msg(message) = error {
        if let Some(exception) = parse_embedded_code(message) {
            return exception;
        }
    }
    let (code, name) = match error {
        ExecError::Timeout | ExecError::QuorumUnsatisfiable => (159, "TIMEOUT_EXCEEDED"),
        // `T262`: an admission refusal carries the limit that fired. Memory is a
        // `241`; the concurrency caps stay `202`.
        ExecError::Admission { limit, .. } if limit.contains("memory") => {
            (241, "MEMORY_LIMIT_EXCEEDED")
        }
        ExecError::Admission { .. } => (202, "TOO_MANY_SIMULTANEOUS_QUERIES"),
        ExecError::LimitExceeded(_) => (241, "MEMORY_LIMIT_EXCEEDED"),
        ExecError::NotSupported(_) | ExecError::NotSupportedByType { .. } => {
            (48, "NOT_IMPLEMENTED")
        }
        _ => (1000, "POCO_EXCEPTION"),
    };
    WireException::new(code, name, error.to_string())
}

fn parse_embedded_code(message: &str) -> Option<WireException> {
    let code = message
        .strip_prefix("clickhouse_code=")?
        .split_whitespace()
        .next()?
        .parse::<u32>()
        .ok()?;
    let rest = message.split("name=").nth(1)?;
    let embedded = rest.split_whitespace().next()?;
    // The one vocabulary is `CODE_TABLE`: the engine's internal snake_case name
    // never reaches the wire.
    let name = spacestorage_chsql::refusal::name_for(code).unwrap_or(embedded);
    Some(WireException::new(code, name, message.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use spacestorage_query::admission::{AdmissionController, AdmissionLimits};
    use spacestorage_query::capability::{ColumnarExec, ColumnarOp, ColumnarResult};
    use std::sync::Arc;

    use crate::dispatch::SessionState;
    use spacestorage_types::ContainerCatalog;

    /// A columnar engine that counts descriptor lookups and refuses to execute:
    /// proving the bridge never runs storage itself.
    struct CountingOps {
        admission: AdmissionController,
        lookups: std::sync::Mutex<u32>,
        executes: std::sync::Mutex<u32>,
    }

    impl CountingOps {
        fn new(limits: AdmissionLimits) -> Arc<Self> {
            Arc::new(Self {
                admission: AdmissionController::new(limits),
                lookups: std::sync::Mutex::new(0),
                executes: std::sync::Mutex::new(0),
            })
        }
    }

    fn test_descriptor(namespace: &str, database: &str, table: &str) -> ColumnarTableInfo {
        let mut descriptor = stub(namespace, database, table);
        descriptor.columns = vec![
            ColumnDef {
                name: "id".into(),
                ordinal: 0,
                domain: spacestorage_types::ValueDomain::Uint64,
                nullable: false,
                default: None,
                comment: None,
                codec: None,
            },
            ColumnDef {
                name: "s".into(),
                ordinal: 1,
                domain: spacestorage_types::ValueDomain::Utf8,
                nullable: false,
                default: None,
                comment: None,
                codec: None,
            },
        ];
        descriptor.order_by = vec!["id".into()];
        descriptor
    }

    impl spacestorage_query::capability::ColumnarCatalog for CountingOps {
        fn table_info(
            &self,
            namespace: &str,
            database: Option<&str>,
            table: &str,
        ) -> Result<ColumnarTableInfo, ExecError> {
            *self.lookups.lock().unwrap() += 1;
            Ok(test_descriptor(
                namespace,
                database.unwrap_or(namespace),
                table,
            ))
        }

        fn list_tables(&self, _namespace: &str) -> Result<Vec<ColumnarTableInfo>, ExecError> {
            Ok(Vec::new())
        }
    }

    impl spacestorage_query::capability::ColumnarCapability for CountingOps {
        fn supports(&self, _op: ColumnarOp) -> bool {
            true
        }
    }

    #[async_trait]
    impl ColumnarOps for CountingOps {
        async fn execute(&self, _ctx: ColumnarExec<'_>) -> Result<ColumnarResult, ExecError> {
            *self.executes.lock().unwrap() += 1;
            Ok(ColumnarResult::default())
        }

        fn admission(&self) -> &AdmissionController {
            &self.admission
        }
    }

    fn session(ops: Arc<CountingOps>) -> SessionState {
        let catalog = Arc::new(std::sync::RwLock::new(ContainerCatalog::new()));
        SessionState::demo_http(catalog).with_columnar(ops)
    }

    fn scan_plan() -> RelationalPlan {
        RelationalPlan {
            ir_version: spacestorage_query::relational::IR_VERSION,
            namespace: "demo".into(),
            database: None,
            table: "t".into(),
            root: spacestorage_query::relational::RelationalNode::Scan(
                spacestorage_query::relational::ScanNode {
                    source: TableSource::User {
                        database: "demo".into(),
                        table: "t".into(),
                    },
                    projection: Vec::new(),
                    alias: None,
                    final_state: false,
                    predicates: Vec::new(),
                    sample: None,
                },
            ),
            read_consistency: spacestorage_query::columnar_ir::ReadConsistency::Local,
            settings: Default::default(),
        }
    }

    /// T120: parse, bind, lower and plan exactly once; the descriptor is looked
    /// up once per statement and execution goes through `ColumnarOps` only.
    #[tokio::test]
    async fn bridge_parses_binds_lowers_and_plans_exactly_once() {
        let ops = CountingOps::new(AdmissionLimits::default());
        let mut session = session(Arc::clone(&ops));
        let reply = execute(&mut session, "SELECT id FROM t", None, None).await;
        assert!(
            matches!(reply, ClickHouseReply::Columnar { .. }),
            "{reply:?}"
        );
        assert_eq!(*ops.lookups.lock().unwrap(), 1);
        assert_eq!(*ops.executes.lock().unwrap(), 1);
    }

    /// T120: a refusal never reaches the engine, never reads storage and never
    /// keeps a slot.
    #[tokio::test]
    async fn bridge_never_executes_and_never_reads_storage() {
        let ops = CountingOps::new(AdmissionLimits::default());
        let mut session = session(Arc::clone(&ops));
        let reply = execute(&mut session, "SELECT nope FROM t", None, None).await;
        match reply {
            ClickHouseReply::Exception(exception) => {
                assert_eq!(exception.code, 47, "{exception:?}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(*ops.executes.lock().unwrap(), 0);
    }

    /// T127: the session's one planner shares the engine's admission budget, so
    /// a merge holding the only slot rejects the next statement with `202`.
    #[tokio::test]
    async fn merge_holding_the_only_slot_refuses_the_next_statement_202() {
        let ops = CountingOps::new(AdmissionLimits {
            max_concurrent_per_node: 1,
            max_concurrent_per_namespace: 1,
            max_memory: 1024 * 1024,
            spill: false,
        });
        let mut session = session(Arc::clone(&ops));
        let _merge_slot = ops.admission.try_acquire("demo", 0).unwrap();

        // The bridge's planner is built over the same controller.
        let planner = session.planner_mut();
        let error = planner
            .execute_relational_typed(
                "demo",
                "ch",
                "clickhouse",
                scan_plan(),
                QueryOptions::default(),
                CancelToken::new(),
                None,
            )
            .await
            .unwrap_err();
        let exception = exception_from_exec_owned(&error);
        assert_eq!(exception.code, 202, "{exception:?}");
        assert_eq!(exception.name, "TOO_MANY_SIMULTANEOUS_QUERIES");
    }

    /// T128: `quorum` on a single-replica W1 table is satisfied locally.
    #[tokio::test]
    async fn read_consistency_quorum_on_one_replica_succeeds() {
        let ops = CountingOps::new(AdmissionLimits::default());
        let mut session = session(Arc::clone(&ops));
        let reply = execute(
            &mut session,
            "SELECT id FROM t SETTINGS spacestorage_read_consistency = 'quorum'",
            None,
            None,
        )
        .await;
        assert!(
            matches!(reply, ClickHouseReply::Columnar { .. }),
            "{reply:?}"
        );
    }

    /// T128: an unknown consistency is `36` before execution.
    #[tokio::test]
    async fn unknown_read_consistency_is_36() {
        let ops = CountingOps::new(AdmissionLimits::default());
        let mut session = session(Arc::clone(&ops));
        let reply = execute(
            &mut session,
            "SELECT id FROM t SETTINGS spacestorage_read_consistency = 'eventual'",
            None,
            None,
        )
        .await;
        match reply {
            ClickHouseReply::Exception(exception) => assert_eq!(exception.code, 36),
            other => panic!("{other:?}"),
        }
        assert_eq!(*ops.executes.lock().unwrap(), 0);
    }
}
