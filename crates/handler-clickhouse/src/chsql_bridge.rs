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
}

/// Execute one ClickHouse statement through the shared columnar engine.
///
/// `default_format` is the HTTP `default_format`/query preference; the statement
/// `FORMAT` wins when present. The native transport always asks for `Native`.
pub async fn execute(
    session: &mut SessionState,
    sql: &str,
    default_format: Option<OutputFormat>,
) -> ClickHouseReply {
    let Some(columnar) = session.columnar.clone() else {
        return exception(
            48,
            "NOT_IMPLEMENTED",
            "the columnar engine is not wired into this handler",
        );
    };

    let planned = match plan(session, columnar.as_ref(), sql) {
        Ok(planned) => planned,
        Err(PlanFailure::Ch(error)) => return exception_from_ch(&error),
        Err(PlanFailure::Wire(error)) => return ClickHouseReply::Exception(error),
    };

    let namespace = session.namespace.clone();
    let principal = session.principal.clone().unwrap_or_else(|| "demo".into());
    let mut options = QueryOptions::default();
    options.principal = Some(principal.clone());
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
        Ok(_) => ClickHouseReply::Ok,
        Err(error) => exception_from_exec(&error),
    }
}

/// Parse → bind → lower, exactly once, resolving the descriptor via the engine.
fn plan(
    session: &SessionState,
    columnar: &dyn ColumnarOps,
    sql: &str,
) -> Result<Planned, PlanFailure> {
    let parsed = spacestorage_chsql::parse(sql)?;
    let namespace = session.namespace.clone();

    let (database, table) = target_of(&parsed, &namespace);
    // `T249`: authorization precedes descriptor lookup, so a foreign-tenant
    // name is `497` and never reveals whether the object exists.
    let write = matches!(
        &parsed.node,
        spacestorage_chsql::ast::StatementKind::Insert(_)
            | spacestorage_chsql::ast::StatementKind::CreateTable(_)
            | spacestorage_chsql::ast::StatementKind::DropTable(_)
    );
    session
        .authorize_columnar(&database, write)
        .map_err(PlanFailure::Wire)?;
    let (descriptor, produces_rows) = match &parsed.node {
        spacestorage_chsql::ast::StatementKind::CreateTable(_)
        | spacestorage_chsql::ast::StatementKind::DropTable(_) => {
            (stub(&namespace, &database, &table), false)
        }
        spacestorage_chsql::ast::StatementKind::Insert(_) => {
            (lookup(columnar, &namespace, &database, &table)?, false)
        }
        spacestorage_chsql::ast::StatementKind::Select(_) => {
            (lookup(columnar, &namespace, &database, &table)?, true)
        }
        spacestorage_chsql::ast::StatementKind::Explain(inner) => {
            let produces = matches!(
                inner.node,
                spacestorage_chsql::ast::StatementKind::Select(_)
            );
            (lookup(columnar, &namespace, &database, &table)?, produces)
        }
    };

    let bound = sema::bind(&parsed, &descriptor, &namespace, &database)?;
    validate_read_consistency(&bound)?;
    let format = bound.format.map(output_format);
    let mut plan = spacestorage_chsql::lower::lower(bound);
    // `T234`: the HTTP `select_sequential_consistency` query parameter is a
    // connection-level default. A statement `SETTINGS` value wins; without one
    // the parameter maps onto the same plan field as the product setting.
    if let Some(consistency) = session.read_consistency {
        if !plan
            .settings
            .contains_key("spacestorage_read_consistency")
        {
            plan.read_consistency = consistency;
        }
    }
    Ok(Planned {
        plan,
        format,
        produces_rows,
    })
}

fn lookup(
    columnar: &dyn ColumnarOps,
    namespace: &str,
    database: &str,
    table: &str,
) -> Result<ColumnarTableInfo, PlanFailure> {
    columnar
        .table_info(namespace, Some(database), table)
        .map_err(|error| PlanFailure::Wire(exception_from_exec_owned(&error)))
}

/// The database and table a statement addresses. Qualified names win; otherwise
/// the session namespace is the database.
fn target_of(
    parsed: &spacestorage_chsql::ast::Statement<spacestorage_chsql::ast::StatementKind>,
    namespace: &str,
) -> (String, String) {
    use spacestorage_chsql::ast::{QualifiedName, StatementKind};

    fn name_of(name: &QualifiedName, namespace: &str) -> (String, String) {
        (
            name.database().unwrap_or(namespace).to_string(),
            name.table().to_string(),
        )
    }

    match &parsed.node {
        StatementKind::CreateTable(create) => name_of(&create.name, namespace),
        StatementKind::DropTable(drop) => name_of(&drop.name, namespace),
        StatementKind::Insert(insert) => name_of(&insert.table, namespace),
        StatementKind::Select(select) => name_of(&select.from, namespace),
        StatementKind::Explain(inner) => target_of(inner, namespace),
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
            },
            ColumnDef {
                name: "s".into(),
                ordinal: 1,
                domain: spacestorage_types::ValueDomain::Utf8,
                nullable: false,
                default: None,
                comment: None,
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
        let reply = execute(&mut session, "SELECT id FROM t", None).await;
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
        let reply = execute(&mut session, "SELECT nope FROM t", None).await;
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
        )
        .await;
        match reply {
            ClickHouseReply::Exception(exception) => assert_eq!(exception.code, 36),
            other => panic!("{other:?}"),
        }
        assert_eq!(*ops.executes.lock().unwrap(), 0);
    }
}
