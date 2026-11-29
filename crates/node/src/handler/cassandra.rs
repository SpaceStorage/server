//! Node adapter for Cassandra CQL handler.

use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use spacestorage_compat::LimitServices;
use spacestorage_handler_cassandra::CassandraHandler;
use spacestorage_query::SharedTimeseriesOps;
use spacestorage_tenancy::NamespaceControl;
use spacestorage_types::ContainerCatalog;
use tokio_util::sync::CancellationToken;

use crate::handler::controlplane_namespaces::ControlPlaneNamespaces;
use crate::handler::{ClientStream, Handler};

pub struct CassandraPortHandler {
    inner: CassandraHandler,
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

    /// `021` T180: wire the one shared time-series engine handle (`FR-116`).
    pub fn with_timeseries(mut self, timeseries: SharedTimeseriesOps) -> Self {
        self.inner = self.inner.with_timeseries(timeseries);
        self
    }

    pub(crate) fn wired_timeseries(&self) -> Option<&SharedTimeseriesOps> {
        self.inner.timeseries.as_ref()
    }
}

fn speak(mut inner: CassandraHandler) -> CassandraPortHandler {
    inner.profile = super::client_dialect();
    CassandraPortHandler { inner }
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
        let h = CassandraPortHandler::new(cat);
        assert_eq!(h.dialect(), Some(DialectProfile::CompleteProduct));
    }
}
