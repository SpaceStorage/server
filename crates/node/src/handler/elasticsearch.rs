//! Node adapter for Elasticsearch HTTP handler.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use spacestorage_compat::LimitServices;
use spacestorage_config::NodeConfig;
use spacestorage_handler_elasticsearch::ElasticsearchHandler;
use spacestorage_release_profile::{HandlerBuildSet, ReleaseProfile};
use spacestorage_search::index::{IndexEngine, SharedCatalog};
use spacestorage_search::{SearchOptions, SyncMode, VersionBand};
use spacestorage_types::ContainerCatalog;
use tokio_util::sync::CancellationToken;

use crate::handler::{ClientStream, Handler};

/// The namespace Increment 1 serves. Basic auth resolves to `demo` and no
/// multi-namespace routing exists yet (`023` Phase 10 owns per-namespace
/// engines); the engine is therefore bound to this one namespace.
pub const SEARCH_NAMESPACE: &str = "demo";

pub struct ElasticsearchPortHandler {
    inner: ElasticsearchHandler,
    node: std::sync::Weak<crate::Node>,
}

impl ElasticsearchPortHandler {
    pub fn new(catalog: Arc<RwLock<ContainerCatalog>>) -> Self {
        Self::with_limits(catalog, LimitServices::built_in())
    }

    pub fn with_limits(
        catalog: Arc<RwLock<ContainerCatalog>>,
        limit_services: LimitServices,
    ) -> Self {
        speak(ElasticsearchHandler::with_limits(catalog, limit_services))
    }

    pub fn with_tenancy(
        catalog: Arc<RwLock<ContainerCatalog>>,
        limit_services: LimitServices,
        tenancy: Arc<spacestorage_tenancy::Tenancy>,
    ) -> Self {
        speak(ElasticsearchHandler::with_limits(catalog, limit_services).with_tenancy(tenancy))
    }

    /// `031` FR-009/FR-010/FR-027: refresh the projected stores from the
    /// control-plane snapshot before serving a production connection.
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

    /// `031` FR-027: idle close on the live OpenSearch/Elasticsearch listener.
    pub fn with_idle_timeout(mut self, idle_timeout: std::time::Duration) -> Self {
        self.inner = self.inner.with_idle_timeout(idle_timeout);
        self
    }

    pub fn with_max_body_bytes(mut self, max_body_bytes: usize) -> Self {
        self.inner = self.inner.with_max_body_bytes(max_body_bytes);
        self
    }

    /// Bind the listener to the resolved starter/declared namespace.
    pub fn with_namespace(mut self, namespace: impl Into<String>) -> Self {
        self.inner = self.inner.with_namespace(namespace);
        self
    }

    /// `031` FR-009/FR-010/FR-027: wire the projected security model.
    pub fn with_security(
        mut self,
        security: Arc<spacestorage_search::security::SecurityModel>,
    ) -> Self {
        self.inner = self.inner.with_security(security);
        self
    }

    /// 023 T064: wire the node's one search engine into this handler.
    pub fn with_search(mut self, search: Arc<IndexEngine>) -> Self {
        self.inner = self.inner.with_search(search);
        self
    }

    /// 023 T065: no engine — every route answers `503 search_engine_unavailable`
    /// with the profile/reason that prevented the engine from being built.
    pub fn refusing_search(mut self, reason: impl Into<String>) -> Self {
        self.inner = self.inner.with_search_refusal(reason);
        self
    }

    /// 020 T108: wire the shared vector engine so `_knn_search` is reachable.
    pub fn with_vector(
        mut self,
        vector: spacestorage_query::capability::SharedVectorCapability,
    ) -> Self {
        self.inner = self.inner.with_vector(vector);
        self
    }

    /// Test-only: the wired capability, to assert the shared-engine injection.
    #[cfg(test)]
    pub(crate) fn wired_vector(
        &self,
    ) -> Option<&spacestorage_query::capability::SharedVectorCapability> {
        self.inner.vector.as_ref()
    }

    /// Test-only: the wired search engine (T064/T065).
    #[cfg(test)]
    pub(crate) fn wired_search(&self) -> Option<&Arc<IndexEngine>> {
        self.inner.search.as_ref()
    }

    /// Test-only: the recorded absence reason (T065).
    #[cfg(test)]
    pub(crate) fn search_refusal(&self) -> Option<&str> {
        self.inner.search_absent_reason.as_deref()
    }
}

fn speak(mut inner: ElasticsearchHandler) -> ElasticsearchPortHandler {
    inner.profile = super::client_dialect();
    ElasticsearchPortHandler {
        inner,
        node: std::sync::Weak::new(),
    }
}

#[async_trait]
impl Handler for ElasticsearchPortHandler {
    fn name(&self) -> &str {
        "elasticsearch"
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

/// What `Node::boot` does about the search engine (`023` T065).
pub(crate) enum SearchEngineDecision {
    /// Build and wire the one engine for the process.
    Build(Arc<IndexEngine>),
    /// Do not build one; the handler refuses with `503` naming this reason.
    Refuse(String),
}

/// Decide whether this node may own a search engine, and build it if it may.
///
/// Two refusals are honest rather than silent: a release profile that forbids
/// the `elasticsearch` handler, and a node with no durable storage at all
/// (`storage.data_dir` and `storage.drives` both absent — the same condition
/// `lifecycle::restore_storage` uses to skip WAL restore). Neither path serves
/// fake data.
pub(crate) fn decide_search_engine(
    profile: ReleaseProfile,
    cfg: &NodeConfig,
    config_path: &Path,
    catalog: SharedCatalog,
) -> SearchEngineDecision {
    if HandlerBuildSet::for_profile(profile).is_forbidden("elasticsearch") {
        return SearchEngineDecision::Refuse(format!(
            "the [{}] release profile forbids the [elasticsearch] handler, so no search \
             engine is wired into this node",
            profile.as_str()
        ));
    }
    if cfg.storage_data_dir.is_none() && cfg.storage.drives.is_empty() {
        return SearchEngineDecision::Refuse(
            "this node has neither [storage.data_dir] nor [storage.drives], so no durable \
             search engine is wired; set storage.data_dir"
                .to_string(),
        );
    }
    let sync = match cfg.storage.sync.as_deref() {
        // Same parse `lifecycle::restore_storage` applies to the WAL; an
        // invalid mode is named instead of silently defaulted.
        Some(text) => match SyncMode::parse(text) {
            Ok(mode) => mode,
            Err(error) => {
                return SearchEngineDecision::Refuse(format!(
                    "[storage.sync] is [{text}], which is not a sync mode: {error}"
                ));
            }
        },
        None => SyncMode::Fdatasync,
    };
    // `contracts/http-surface-increment1.md` §7: the band is configuration and
    // is never a hardcoded release. `protocols.opensearch` carries no band
    // field yet (only the handler alias), so the documented default stands.
    let version_band = VersionBand::default();
    let options = SearchOptions {
        version_band,
        ..SearchOptions::rooted_at(index_root(cfg, config_path))
    };
    let search_namespace = crate::resolve_listener_namespace(
        cfg.cluster.starter_namespace.as_deref(),
        cfg.namespaces.iter().map(|declared| declared.name.as_str()),
        SEARCH_NAMESPACE,
    );
    SearchEngineDecision::Build(Arc::new(IndexEngine::new(
        options,
        catalog,
        search_namespace,
        cfg.node_name.clone(),
        sync,
    )))
}

/// `<storage.data_dir>` when configured, else `<config parent>/data` — the
/// same fallback `lifecycle::restore_storage` and `start_membership` use.
fn index_root(cfg: &NodeConfig, config_path: &Path) -> PathBuf {
    cfg.storage_data_dir
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            config_path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join("data")
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_compat::DialectProfile;
    use spacestorage_handler_elasticsearch::{EsReply, SessionState, dispatch};
    use spacestorage_types::ContainerCatalog;

    #[test]
    fn port_speaks_complete_product_aggregations() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let h = ElasticsearchPortHandler::new(Arc::clone(&cat));
        assert_eq!(h.dialect(), Some(DialectProfile::CompleteProduct));
        let mut session = SessionState::demo(cat);
        session.profile = h.dialect().unwrap();
        assert!(matches!(
            dispatch(&mut session, "CREATE_INDEX", &["docs"]),
            EsReply::Ok(_)
        ));
        assert!(matches!(
            dispatch(&mut session, "INDEX", &["docs", "1", r#"{"n":3}"#]),
            EsReply::Ok(_)
        ));
        match dispatch(&mut session, "AGG_TERMS", &["docs", "n"]) {
            EsReply::Ok(body) => assert!(body.get("aggregations").is_some(), "{body}"),
            other => panic!("{other:?}"),
        }
    }
}
