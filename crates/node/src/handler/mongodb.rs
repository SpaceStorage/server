//! Node adapter for the MongoDB (OP_MSG) handler.
//!
//! Dedicated port: the handler name is `mongodb`, and it is registered on its
//! own entrypoint, never shared with another protocol (FR-MDB-001). The first
//! binary refuses `handler mongodb` at validation time (`entrypoint_unknown_handler`);
//! the crate is still linked so `built_handler_names()` reports it.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use spacestorage_compat::LimitServices;
use spacestorage_handler_mongodb::{
    MongoDbAuth, MongoDbHandler,
    rename::RenamePolicy,
};
use spacestorage_types::ContainerCatalog;
use tokio_util::sync::CancellationToken;

use crate::handler::{ClientStream, Handler};

pub struct MongoDbPortHandler {
    inner: MongoDbHandler,
    node: std::sync::Weak<crate::Node>,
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
        Self {
            inner: {
                let mut h = MongoDbHandler::with_limits(catalog, auth, limit_services);
                h.profile = super::client_dialect();
                h
            },
            node: std::sync::Weak::new(),
        }
    }

    pub fn with_idle_timeout(mut self, idle_timeout: std::time::Duration) -> Self {
        self.inner = self.inner.with_idle_timeout(idle_timeout);
        self
    }

    pub fn with_node_sync(mut self, node: std::sync::Weak<crate::Node>) -> Self {
        self.node = node.clone();
        let weak = node;
        self.inner = self.inner.with_identity_refresh(std::sync::Arc::new(move || {
            let weak = weak.clone();
            Box::pin(async move {
                if let Some(node) = weak.upgrade() {
                    crate::lifecycle::refresh_projected_identity(node.as_ref()).await;
                }
            })
        }));
        self
    }

    /// `030` phase 8: wire the node's commit service for durable document rows.
    pub fn with_commit(mut self, commit: Arc<dyn spacestorage_commit::CommitService>) -> Self {
        self.inner = self.inner.with_commit(commit);
        self
    }

    pub fn with_rename_policy(mut self, policy: RenamePolicy) -> Self {
        self.inner = self.inner.with_rename_policy(policy);
        self
    }

    pub(crate) fn auth(&self) -> &Arc<MongoDbAuth> {
        &self.inner.auth
    }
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
        if let Some(node) = self.node.upgrade() {
            if crate::production_profile(&node.config.load()) {
                if let Some(cp) = node.controlplane.read().await.as_ref() {
                    let snapshot = cp.cluster_snapshot();
                    let _ = crate::lifecycle::sync_from_cluster(node.as_ref(), &snapshot);
                }
            }
        }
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

/// Fail-closed MongoDB auth: shared projection store, no lab bootstrap login (`031`).
pub fn production_mongodb_auth(
    principals: Arc<spacestorage_authz::PrincipalStore>,
    projected_bindings: Arc<RwLock<HashMap<String, Vec<String>>>>,
) -> Arc<MongoDbAuth> {
    Arc::new(MongoDbAuth::with_projected_bindings(
        principals,
        Some(projected_bindings),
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
