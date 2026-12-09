//! LocalEngine — RF=1 / unit-test path without internodes.

use crate::cancel::CancelToken;
use crate::catalog_exec::{QueryResult, SharedCatalog, execute_adhoc_sql};
use crate::engine::QueryEngine;
use crate::error::ExecError;
use crate::options::QueryOptions;
use crate::request::LogicalRequest;

pub struct LocalEngine {
    catalog: SharedCatalog,
}

impl LocalEngine {
    pub fn new(catalog: SharedCatalog) -> Self {
        Self { catalog }
    }
}

#[async_trait::async_trait]
impl QueryEngine for LocalEngine {
    async fn execute(
        &self,
        namespace: &str,
        _session: &str,
        _protocol: &str,
        request: LogicalRequest,
        _options: QueryOptions,
        cancel: CancelToken,
    ) -> Result<QueryResult, ExecError> {
        cancel.check()?;
        match request {
            LogicalRequest::AdHocSql { sql }
            | LogicalRequest::Ddl { sql, .. }
            | LogicalRequest::Mutate { sql, .. } => {
                execute_adhoc_sql(&self.catalog, namespace, &sql)
            }
            LogicalRequest::Scan { container, filter } => {
                let sql = match filter {
                    Some(f) => format!("SELECT * FROM {container} WHERE {f}"),
                    None => format!("SELECT * FROM {container}"),
                };
                execute_adhoc_sql(&self.catalog, namespace, &sql)
            }
            LogicalRequest::Relational(_) => {
                Err(ExecError::NotSupported("relational:execute_async".into()))
            }
            other => Err(ExecError::NotSupported(format!("local:{other:?}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::columnar_ir::ReadConsistency;
    use crate::engine::QueryEngine;
    use crate::relational::{RelationalNode, RelationalPlan, ScanNode, TableSource};
    use std::sync::{Arc, RwLock};

    /// T023: the sync executor never grows a second columnar path; a relational
    /// request routed here is a wiring bug and says so.
    #[tokio::test]
    async fn relational_on_the_sync_executor_is_a_wiring_bug() {
        let catalog: SharedCatalog =
            Arc::new(RwLock::new(spacestorage_types::ContainerCatalog::new()));
        let engine = LocalEngine::new(catalog);
        let plan = RelationalPlan {
            ir_version: crate::relational::IR_VERSION,
            namespace: "ns".into(),
            database: None,
            table: "t".into(),
            root: RelationalNode::Scan(ScanNode {
                source: TableSource::User {
                    database: "default".into(),
                    table: "t".into(),
                },
                projection: Vec::new(),
                alias: None,
                final_state: false,
                predicates: Vec::new(),
                sample: None,
            }),
            read_consistency: ReadConsistency::Local,
            settings: Default::default(),
        };
        let error = engine
            .execute(
                "ns",
                "s",
                "http",
                LogicalRequest::Relational(Box::new(plan)),
                QueryOptions::default(),
                CancelToken::new(),
            )
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("relational:execute_async"),
            "{error}"
        );
    }
}
