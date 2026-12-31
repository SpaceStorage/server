//! Node adapter for S3 handler.

use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use spacestorage_compat::LimitServices;
use spacestorage_config::model::S3ProtocolDecl;
use spacestorage_handler_s3::S3Handler;
use spacestorage_query::SharedTimeseriesOps;
use spacestorage_types::ContainerCatalog;
use tokio_util::sync::CancellationToken;

use crate::handler::{ClientStream, Handler};

pub struct S3PortHandler {
    inner: S3Handler,
    node: std::sync::Weak<crate::Node>,
}

impl S3PortHandler {
    pub fn new(catalog: Arc<RwLock<ContainerCatalog>>) -> Self {
        Self::with_limits(catalog, LimitServices::built_in())
    }

    pub fn with_limits(
        catalog: Arc<RwLock<ContainerCatalog>>,
        limit_services: LimitServices,
    ) -> Self {
        speak(S3Handler::with_limits(catalog, limit_services))
    }

    pub fn with_tenancy(
        catalog: Arc<RwLock<ContainerCatalog>>,
        limit_services: LimitServices,
        tenancy: Arc<spacestorage_tenancy::Tenancy>,
    ) -> Self {
        speak(S3Handler::with_limits(catalog, limit_services).with_tenancy(tenancy))
    }

    pub fn with_tenancy_and_protocol(
        catalog: Arc<RwLock<ContainerCatalog>>,
        limit_services: LimitServices,
        tenancy: Arc<spacestorage_tenancy::Tenancy>,
        proto: S3ProtocolDecl,
    ) -> Self {
        speak(
            S3Handler::with_limits(catalog, limit_services)
                .with_tenancy(tenancy)
                .with_protocol_config(
                    proto.region,
                    proto.virtual_host_suffix,
                    proto.multipart_idle,
                    proto.multipart_min_part,
                    proto.multipart_max_parts,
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

    pub fn with_production_tenants(
        mut self,
        principals: Arc<spacestorage_authz::PrincipalStore>,
        access_keys: Arc<spacestorage_authz::AccessKeyStore>,
    ) -> Self {
        self.inner = self
            .inner
            .with_production_tenants(principals, access_keys);
        self
    }

    /// `031` T104: refresh the projected principal and access-key stores before
    /// serving production S3 so rotation/revocation is visible immediately.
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

    pub fn with_request_limits(
        mut self,
        max_request_bytes: u64,
        idle_timeout: std::time::Duration,
    ) -> Self {
        self.inner = self
            .inner
            .with_request_limits(max_request_bytes, idle_timeout);
        self
    }

    pub(crate) fn wired_timeseries(&self) -> Option<&SharedTimeseriesOps> {
        self.inner.timeseries.as_ref()
    }
}

fn speak(mut inner: S3Handler) -> S3PortHandler {
    inner.profile = super::client_dialect();
    S3PortHandler {
        inner,
        node: std::sync::Weak::new(),
    }
}

#[async_trait]
impl Handler for S3PortHandler {
    fn name(&self) -> &str {
        "s3"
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
        let h = S3PortHandler::new(cat);
        assert_eq!(h.dialect(), Some(DialectProfile::CompleteProduct));
    }
}
