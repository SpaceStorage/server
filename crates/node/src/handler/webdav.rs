//! Node adapter for WebDAV handler.

use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use spacestorage_compat::LimitServices;
use spacestorage_config::model::WebDavProtocolDecl;
use spacestorage_handler_webdav::{WebDavHandler, WebDavProtocol};
use spacestorage_query::SharedTimeseriesOps;
use spacestorage_types::ContainerCatalog;
use tokio_util::sync::CancellationToken;

use crate::handler::{ClientStream, Handler};

pub struct WebDavPortHandler {
    inner: WebDavHandler,
    node: std::sync::Weak<crate::Node>,
}

impl WebDavPortHandler {
    pub fn new(catalog: Arc<RwLock<ContainerCatalog>>) -> Self {
        Self::with_limits(catalog, LimitServices::built_in())
    }

    pub fn with_limits(
        catalog: Arc<RwLock<ContainerCatalog>>,
        limit_services: LimitServices,
    ) -> Self {
        speak(WebDavHandler::with_limits(catalog, limit_services))
    }

    pub fn with_tenancy(
        catalog: Arc<RwLock<ContainerCatalog>>,
        limit_services: LimitServices,
        tenancy: Arc<spacestorage_tenancy::Tenancy>,
    ) -> Self {
        speak(WebDavHandler::with_limits(catalog, limit_services).with_tenancy(tenancy))
    }

    /// 022 T015: node wiring for `protocols.webdav.*` + the namespace-bound
    /// credential resolver (mirrors `S3PortHandler::with_tenancy_and_protocol`).
    pub fn with_tenancy_and_protocol(
        catalog: Arc<RwLock<ContainerCatalog>>,
        limit_services: LimitServices,
        tenancy: Arc<spacestorage_tenancy::Tenancy>,
        proto: WebDavProtocolDecl,
    ) -> Self {
        speak(
            WebDavHandler::with_limits(catalog, limit_services)
                .with_tenancy(tenancy)
                .with_protocol(
                    WebDavProtocol::new(
                        proto.realm,
                        proto.lock_timeout_default,
                        proto.lock_timeout_max,
                        proto.propfind_cap,
                        proto.locks_container,
                    )
                    .with_request_limits(proto.max_request_bytes, proto.idle_timeout),
                ),
        )
    }

    /// `030` T042: wire the node's commit service for async container create.
    pub fn with_commit(mut self, commit: Arc<dyn spacestorage_commit::CommitService>) -> Self {
        self.inner = self.inner.with_commit(commit);
        self
    }

    /// `021` T180: wire the one shared time-series engine handle (`FR-116`).
    pub fn with_timeseries(mut self, timeseries: SharedTimeseriesOps) -> Self {
        self.inner = self.inner.with_timeseries(timeseries);
        self
    }

    /// `020`/`022`: wire the shared vector capability for `REPORT` type ops.
    pub fn with_vector(
        mut self,
        vector: spacestorage_query::capability::SharedVectorCapability,
    ) -> Self {
        self.inner = self.inner.with_vector(vector);
        self
    }

    pub fn with_production_tenants(
        mut self,
        principals: Arc<spacestorage_authz::PrincipalStore>,
    ) -> Self {
        self.inner = self.inner.with_production_tenants(principals);
        self
    }

    pub(crate) fn wired_timeseries(&self) -> Option<&SharedTimeseriesOps> {
        self.inner.timeseries.as_ref()
    }
}

fn speak(mut inner: WebDavHandler) -> WebDavPortHandler {
    inner.profile = super::client_dialect();
    WebDavPortHandler {
        inner,
        node: std::sync::Weak::new(),
    }
}

impl WebDavPortHandler {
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

#[async_trait]
impl Handler for WebDavPortHandler {
    fn name(&self) -> &str {
        "webdav"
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

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_compat::DialectProfile;
    use spacestorage_types::ContainerCatalog;

    #[test]
    fn port_speaks_complete_product() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let h = WebDavPortHandler::new(cat);
        assert_eq!(h.dialect(), Some(DialectProfile::CompleteProduct));
    }
}
