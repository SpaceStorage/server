//! Node adapter for the MongoDB (OP_MSG) handler.
//!
//! Dedicated port: the handler name is `mongodb`, and it is registered on its
//! own entrypoint, never shared with another protocol (FR-MDB-001). The first
//! binary refuses `handler mongodb` at validation time (`entrypoint_unknown_handler`);
//! the crate is still linked so `built_handler_names()` reports it.

use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use spacestorage_compat::LimitServices;
use spacestorage_handler_mongodb::{MongoDbAuth, MongoDbHandler};
use spacestorage_types::ContainerCatalog;
use tokio_util::sync::CancellationToken;

use crate::handler::{ClientStream, Handler};

pub struct MongoDbPortHandler {
    inner: MongoDbHandler,
}

impl MongoDbPortHandler {
    pub fn new(catalog: Arc<RwLock<ContainerCatalog>>, auth: Arc<MongoDbAuth>) -> Self {
        Self::with_limits(catalog, auth, LimitServices::built_in())
    }

    pub fn with_limits(
        catalog: Arc<RwLock<ContainerCatalog>>,
        auth: Arc<MongoDbAuth>,
        limit_services: LimitServices,
    ) -> Self {
        speak(MongoDbHandler::with_limits(catalog, auth, limit_services))
    }

    /// `030` phase 8: wire the node's commit service for durable document rows.
    pub fn with_commit(mut self, commit: Arc<dyn spacestorage_commit::CommitService>) -> Self {
        self.inner = self.inner.with_commit(commit);
        self
    }

    pub(crate) fn auth(&self) -> &Arc<MongoDbAuth> {
        &self.inner.auth
    }
}

fn speak(mut inner: MongoDbHandler) -> MongoDbPortHandler {
    inner.profile = super::client_dialect();
    MongoDbPortHandler { inner }
}

#[async_trait]
impl Handler for MongoDbPortHandler {
    fn name(&self) -> &str {
        spacestorage_handler_mongodb::HANDLER_NAME
    }

    fn kind(&self) -> &str {
        "protocol"
    }

    fn owner(&self) -> &str {
        "02-protocol-drivers"
    }

    async fn serve(&self, stream: ClientStream, cancel: CancellationToken) {
        self.inner.serve(stream, cancel).await;
    }

    fn dialect(&self) -> Option<spacestorage_compat::DialectProfile> {
        Some(self.inner.profile)
    }
}

/// The one identity store the shipped daemon wires into the MongoDB port: the
/// product `014` demo login (`demo`/`demo`) confined to the `demo` namespace,
/// the same first-binary convention the PostgreSQL and ClickHouse adapters use.
pub fn bootstrap_mongodb_auth() -> Arc<MongoDbAuth> {
    Arc::new(MongoDbAuth::bootstrap(
        BOOTSTRAP_LOGIN,
        BOOTSTRAP_PASSWORD,
        &[BOOTSTRAP_NAMESPACE],
    ))
}

pub const BOOTSTRAP_LOGIN: &str = "demo";
pub const BOOTSTRAP_PASSWORD: &str = "demo";
pub const BOOTSTRAP_NAMESPACE: &str = "demo";

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_compat::DialectProfile;

    #[test]
    fn port_speaks_complete_product() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let h = MongoDbPortHandler::new(cat, bootstrap_mongodb_auth());
        assert_eq!(h.dialect(), Some(DialectProfile::CompleteProduct));
        assert_eq!(h.name(), "mongodb");
    }

    #[test]
    fn bootstrap_principal_is_bound_to_the_demo_namespace() {
        let auth = bootstrap_mongodb_auth();
        assert!(auth.has_binding("demo"));
        assert!(auth.authorizes("demo", "demo"));
        assert!(!auth.authorizes("demo", "admin"));
    }
}
