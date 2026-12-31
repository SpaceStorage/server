//! Node adapters for ClickHouse native + HTTP.

use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use spacestorage_compat::LimitServices;
use spacestorage_handler_clickhouse::{ClickHouseHttpHandler, ClickHouseNativeHandler};
use spacestorage_query::SharedTimeseriesOps;
use spacestorage_tenancy::NamespaceControl;
use spacestorage_types::ContainerCatalog;
use tokio_util::sync::CancellationToken;

use crate::handler::controlplane_namespaces::ControlPlaneNamespaces;
use crate::handler::{ClientStream, Handler};

pub struct ClickHousePortHandler {
    inner: ClickHouseNativeHandler,
    node: std::sync::Weak<crate::Node>,
    production_profile: bool,
}

impl ClickHousePortHandler {
    pub fn new(catalog: Arc<RwLock<ContainerCatalog>>) -> Self {
        Self::with_limits(catalog, LimitServices::built_in())
    }

    pub fn with_limits(
        catalog: Arc<RwLock<ContainerCatalog>>,
        limit_services: LimitServices,
    ) -> Self {
        speak_native(ClickHouseNativeHandler::with_limits(
            catalog,
            limit_services,
        ))
    }

    /// `031` T101: refresh the projected principal store before serving a
    /// production connection, like the other protocol adapters.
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

    pub fn with_idle_timeout(mut self, idle_timeout: std::time::Duration) -> Self {
        self.inner = self.inner.with_idle_timeout(idle_timeout);
        self
    }

    pub fn with_max_body_bytes(mut self, max_body_bytes: u64) -> Self {
        self.inner = self.inner.with_max_body_bytes(max_body_bytes);
        self
    }

    /// `031` T101: fail closed if the daemon is in production profile without
    /// a projected identity store wired.
    pub fn with_production_profile(mut self, production_profile: bool) -> Self {
        self.production_profile = production_profile;
        self
    }

    pub fn with_tenancy(
        catalog: Arc<RwLock<ContainerCatalog>>,
        limit_services: LimitServices,
        tenancy: Arc<spacestorage_tenancy::Tenancy>,
    ) -> Self {
        speak_native(
            ClickHouseNativeHandler::with_limits(catalog, limit_services).with_tenancy(tenancy),
        )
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
        speak_native(
            ClickHouseNativeHandler::with_limits(catalog, limit_services)
                .with_tenancy(tenancy)
                .with_namespace_control(control),
        )
    }

    /// `021` T180: wire the one shared time-series engine handle (`FR-116`).
    pub fn with_timeseries(mut self, timeseries: SharedTimeseriesOps) -> Self {
        self.inner = self.inner.with_timeseries(timeseries);
        self
    }

    /// `025` T133/T134: share the node's columnar slot. The engine is opened
    /// during restore, after registration, so the handler reads the slot per
    /// connection instead of holding a stale `None`.
    pub fn with_columnar_slot(
        mut self,
        columnar: Arc<RwLock<Option<spacestorage_query::capability::SharedColumnarOps>>>,
    ) -> Self {
        self.inner = self.inner.with_columnar_slot(columnar);
        self
    }

    /// `025` T249/T252: authenticate through the product `014` store. Both
    /// node adapters are handed the same [`bootstrap_clickhouse_auth`] handle,
    /// so the daemon never falls back to the hardcoded `demo`/`demo` path.
    pub fn with_auth(mut self, auth: Arc<spacestorage_handler_clickhouse::ClickHouseAuth>) -> Self {
        self.inner = self.inner.with_auth(auth);
        self
    }

    pub(crate) fn wired_columnar(
        &self,
    ) -> Option<spacestorage_query::capability::SharedColumnarOps> {
        self.inner.columnar.read().expect("columnar slot").clone()
    }

    pub(crate) fn wired_timeseries(&self) -> Option<&SharedTimeseriesOps> {
        self.inner.timeseries.as_ref()
    }
}

/// `025` T252: the one identity store the shipped daemon wires into both
/// ClickHouse ports. The bootstrap principal is the product `014` demo login
/// (`demo`/`demo`) confined to the `demo` namespace — the same first-binary
/// convention the PostgreSQL adapter uses (`UserStore::demo()`), not a
/// ClickHouse-specific shadow store.
pub fn bootstrap_clickhouse_auth() -> Arc<spacestorage_handler_clickhouse::ClickHouseAuth> {
    Arc::new(spacestorage_handler_clickhouse::ClickHouseAuth::bootstrap(
        BOOTSTRAP_LOGIN,
        BOOTSTRAP_PASSWORD,
        BOOTSTRAP_NAMESPACE,
    ))
}

/// `031` T101: production ClickHouse auth backed by the projected cluster
/// `PrincipalStore`; each principal's namespace binding is resolved dynamically
/// through the tenancy registry. No demo/demo bootstrap login exists.
pub fn production_clickhouse_auth(
    principals: Arc<spacestorage_authz::PrincipalStore>,
    tenancy: Arc<spacestorage_tenancy::Tenancy>,
) -> Arc<spacestorage_handler_clickhouse::ClickHouseAuth> {
    Arc::new(spacestorage_handler_clickhouse::ClickHouseAuth::production(
        principals, tenancy,
    ))
}

/// The identity the shipped daemon exposes until `014` can provision more.
pub const BOOTSTRAP_LOGIN: &str = "demo";
/// The bootstrap password (documented in `quickstart.md` §4/§5).
pub const BOOTSTRAP_PASSWORD: &str = "demo";
/// The namespace the bootstrap principal is confined to.
pub const BOOTSTRAP_NAMESPACE: &str = "demo";

fn speak_native(mut inner: ClickHouseNativeHandler) -> ClickHousePortHandler {
    inner.profile = super::client_dialect();
    ClickHousePortHandler {
        inner,
        node: std::sync::Weak::new(),
        production_profile: false,
    }
}

#[async_trait]
impl Handler for ClickHousePortHandler {
    fn name(&self) -> &str {
        "clickhouse"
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
        if self.production_profile && self.inner.auth.is_none() {
            tracing::warn!("clickhouse native listener refused: production profile without projected auth");
            return;
        }
        self.inner.serve(stream, cancel).await;
    }

    fn dialect(&self) -> Option<spacestorage_compat::DialectProfile> {
        Some(self.inner.profile)
    }
}

pub struct ClickHouseHttpPortHandler {
    inner: ClickHouseHttpHandler,
    node: std::sync::Weak<crate::Node>,
    production_profile: bool,
}

impl ClickHouseHttpPortHandler {
    pub fn with_body_limits(
        mut self,
        max_body_bytes: u64,
        idle_timeout: std::time::Duration,
    ) -> Self {
        self.inner = self.inner.with_body_limits(max_body_bytes, idle_timeout);
        self
    }

    pub fn new(catalog: Arc<RwLock<ContainerCatalog>>) -> Self {
        Self::with_limits(catalog, LimitServices::built_in())
    }

    pub fn with_limits(
        catalog: Arc<RwLock<ContainerCatalog>>,
        limit_services: LimitServices,
    ) -> Self {
        speak_http(ClickHouseHttpHandler::with_limits(catalog, limit_services))
    }

    /// `031` T101: refresh projected principals before serving production HTTP.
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

    /// `031` T101: fail closed if production profile has no projected auth.
    pub fn with_production_profile(mut self, production_profile: bool) -> Self {
        self.production_profile = production_profile;
        self
    }

    pub fn with_tenancy(
        catalog: Arc<RwLock<ContainerCatalog>>,
        limit_services: LimitServices,
        tenancy: Arc<spacestorage_tenancy::Tenancy>,
    ) -> Self {
        speak_http(
            ClickHouseHttpHandler::with_limits(catalog, limit_services).with_tenancy(tenancy),
        )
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
        speak_http(
            ClickHouseHttpHandler::with_limits(catalog, limit_services)
                .with_tenancy(tenancy)
                .with_namespace_control(control),
        )
    }

    /// `021` T180: wire the one shared time-series engine handle (`FR-116`).
    pub fn with_timeseries(mut self, timeseries: SharedTimeseriesOps) -> Self {
        self.inner = self.inner.with_timeseries(timeseries);
        self
    }

    /// `025` T133/T134: share the node's columnar slot. The engine is opened
    /// during restore, after registration, so the handler reads the slot per
    /// connection instead of holding a stale `None`.
    pub fn with_columnar_slot(
        mut self,
        columnar: Arc<RwLock<Option<spacestorage_query::capability::SharedColumnarOps>>>,
    ) -> Self {
        self.inner = self.inner.with_columnar_slot(columnar);
        self
    }

    /// `025` T249/T252: authenticate through the product `014` store. Both
    /// node adapters are handed the same [`bootstrap_clickhouse_auth`] handle,
    /// so the daemon never falls back to the hardcoded `demo`/`demo` path.
    pub fn with_auth(mut self, auth: Arc<spacestorage_handler_clickhouse::ClickHouseAuth>) -> Self {
        self.inner = self.inner.with_auth(auth);
        self
    }

    pub(crate) fn wired_columnar(
        &self,
    ) -> Option<spacestorage_query::capability::SharedColumnarOps> {
        self.inner.columnar.read().expect("columnar slot").clone()
    }

    pub(crate) fn wired_timeseries(&self) -> Option<&SharedTimeseriesOps> {
        self.inner.timeseries.as_ref()
    }
}

fn speak_http(mut inner: ClickHouseHttpHandler) -> ClickHouseHttpPortHandler {
    inner.profile = super::client_dialect();
    ClickHouseHttpPortHandler {
        inner,
        node: std::sync::Weak::new(),
        production_profile: false,
    }
}

#[async_trait]
impl Handler for ClickHouseHttpPortHandler {
    fn name(&self) -> &str {
        "clickhouse-http"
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
        if self.production_profile && self.inner.auth.is_none() {
            tracing::warn!("clickhouse http listener refused: production profile without projected auth");
            return;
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
    use spacestorage_handler_clickhouse::{ClickHouseReply, SessionState, dispatch};
    use spacestorage_types::ContainerCatalog;

    #[test]
    fn both_ports_run_group_by() {
        let native_cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let http_cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let native = ClickHousePortHandler::new(Arc::clone(&native_cat));
        let http = ClickHouseHttpPortHandler::new(Arc::clone(&http_cat));
        assert_eq!(native.dialect(), Some(DialectProfile::CompleteProduct));
        assert_eq!(http.dialect(), Some(DialectProfile::CompleteProduct));
        for (profile, mut session) in [
            (
                native.dialect().unwrap(),
                SessionState::demo_native(native_cat),
            ),
            (http.dialect().unwrap(), SessionState::demo_http(http_cat)),
        ] {
            session.profile = profile;
            assert!(matches!(
                dispatch(&mut session, "CREATE", &["TABLE", "t"]),
                ClickHouseReply::Ok
            ));
            assert!(matches!(
                dispatch(&mut session, "INSERT", &["t", "1", r#"{"id":"a","n":1}"#]),
                ClickHouseReply::Ok
            ));
            match dispatch(&mut session, "GROUP_BY", &["t", "id", "n"]) {
                ClickHouseReply::Rows(_) | ClickHouseReply::Ok => {}
                other => panic!("{other:?}"),
            }
        }
    }
}
