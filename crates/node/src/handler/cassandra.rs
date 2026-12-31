//! Node adapter for Cassandra CQL handler.

use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use spacestorage_compat::LimitServices;
use spacestorage_handler_cassandra::CassandraHandler;
use spacestorage_handler_cassandra::engine::CassandraEngine;
use spacestorage_query::SharedTimeseriesOps;
use spacestorage_tenancy::NamespaceControl;
use spacestorage_types::ContainerCatalog;
use tokio_util::sync::CancellationToken;

use crate::handler::controlplane_namespaces::ControlPlaneNamespaces;
use crate::handler::{ClientStream, Handler};

pub struct CassandraPortHandler {
    inner: CassandraHandler,
    /// Shared handle to the node's Cassandra engine, opened during startup.
    engine: Option<Arc<tokio::sync::RwLock<Option<Arc<CassandraEngine>>>>>,
    commit: Option<Arc<dyn spacestorage_commit::CommitService>>,
    node: std::sync::Weak<crate::Node>,
}

impl CassandraPortHandler {
    pub fn new(catalog: Arc<RwLock<ContainerCatalog>>) -> Self {
        Self::with_limits(catalog, LimitServices::built_in())
    }

    pub fn with_limits(
        catalog: Arc<RwLock<ContainerCatalog>>,
        limit_services: LimitServices,
    ) -> Self {
        speak(CassandraHandler::with_limits(catalog, limit_services))
    }

    pub fn with_tenancy(
        catalog: Arc<RwLock<ContainerCatalog>>,
        limit_services: LimitServices,
        tenancy: Arc<spacestorage_tenancy::Tenancy>,
    ) -> Self {
        speak(CassandraHandler::with_limits(catalog, limit_services).with_tenancy(tenancy))
    }

    pub fn with_namespace_control(
        catalog: Arc<RwLock<ContainerCatalog>>,
        limit_services: LimitServices,
        controlplane: Arc<
            tokio::sync::RwLock<Option<Arc<spacestorage_controlplane::ControlPlane>>>,
        >,
        tenancy: Arc<spacestorage_tenancy::Tenancy>,
    ) -> Self {
        let control: Arc<dyn NamespaceControl> = Arc::new(ControlPlaneNamespaces {
            controlplane,
            tenancy: Arc::clone(&tenancy),
            catalog: Arc::clone(&catalog),
        });
        speak(
            CassandraHandler::with_limits(catalog, limit_services)
                .with_tenancy(tenancy)
                .with_namespace_control(control),
        )
    }

    /// Serve the real engine over the native protocol once it is open.
    pub fn with_engine_handle(
        mut self,
        engine: Arc<tokio::sync::RwLock<Option<Arc<CassandraEngine>>>>,
    ) -> Self {
        self.engine = Some(engine);
        self
    }

    /// `021` T180: wire the one shared time-series engine handle (`FR-116`).
    pub fn with_timeseries(mut self, timeseries: SharedTimeseriesOps) -> Self {
        self.inner = self.inner.with_timeseries(timeseries);
        self
    }

    pub(crate) fn wired_timeseries(&self) -> Option<&SharedTimeseriesOps> {
        self.inner.timeseries.as_ref()
    }

    /// `030` T072: inject the node's shared commit service into the CQL engine.
    pub fn with_commit(mut self, commit: Arc<dyn spacestorage_commit::CommitService>) -> Self {
        self.commit = Some(commit);
        self
    }

    /// `031` T099: production handshakes authenticate against projected
    /// cluster principals and one-namespace bindings.
    pub fn with_production_auth(
        mut self,
        principals: Arc<spacestorage_authz::PrincipalStore>,
        tenancy: Arc<spacestorage_tenancy::Tenancy>,
    ) -> Self {
        self.inner = self.inner.with_production_auth(Arc::new(
            spacestorage_handler_cassandra::auth::ProductionAuth::new(principals, tenancy),
        ));
        self
    }

    pub fn with_idle_timeout(mut self, idle_timeout: std::time::Duration) -> Self {
        self.inner = self.inner.with_idle_timeout(idle_timeout);
        self
    }

    pub fn with_max_frame_bytes(mut self, max_frame_bytes: u64) -> Self {
        self.inner = self.inner.with_max_frame_bytes(max_frame_bytes);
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
}

fn speak(mut inner: CassandraHandler) -> CassandraPortHandler {
    inner.profile = super::client_dialect();
        CassandraPortHandler {
            inner,
            engine: None,
            commit: None,
            node: std::sync::Weak::new(),
        }
}

#[async_trait]
impl Handler for CassandraPortHandler {
    fn name(&self) -> &str {
        "cassandra"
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
        let engine = match self.engine.as_ref() {
            Some(handle) => handle.read().await.clone(),
            None => None,
        };
        match engine {
            Some(engine) => {
                let engine = if let Some(commit) = &self.commit {
                    Arc::clone(&engine).with_commit(Arc::clone(commit))
                } else {
                    engine
                };
                self.inner.for_engine(engine).serve(stream, cancel).await
            }
            None => self.inner.serve(stream, cancel).await,
        }
    }

    fn dialect(&self) -> Option<spacestorage_compat::DialectProfile> {
        Some(self.inner.profile)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_compat::DialectProfile;
    use spacestorage_types::ContainerCatalog;

    #[test]
    fn port_speaks_complete_product() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let h = CassandraPortHandler::new(cat);
        assert_eq!(h.dialect(), Some(DialectProfile::CompleteProduct));
    }
}
