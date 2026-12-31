//! Node adapter for the ClickHouse admin console (`025` W6, `FR-CH-222`–
//! `FR-CH-227`).
//!
//! The console is served only when the node actually has a ClickHouse engine
//! open in its columnar slot. `router(node)` is rebuilt per admin-http
//! connection, so a node that has not opened an engine mounts no `/ui/ch` page
//! and no `/v1/ch/*` route at all (`FR-CH-233`: absent, not fake).
//!
//! Authentication is the existing `014` session path, not a panel-specific
//! check: [`ChUiAuthenticator`] calls [`super::admin_http::require_ui_session`],
//! which already refuses a namespace-scoped session for `/ui/ch` through
//! `section_refusal`. Authorization inside every panel then goes through the
//! very same handler gate a ClickHouse client hits.

use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::http::HeaderMap;
use axum::response::Response;

use spacestorage_admin_ui::UiPrincipal;
use spacestorage_query::capability::SharedColumnarOps;

use super::http::{ChUiAuthenticator, ChUiState, ch_ui_router};
use super::{ChUiConfig, ChUiService};
use crate::Node;
use crate::handler::admin_http::require_ch_api_session;

/// Resolve a console request through the node's `014` session store.
struct SessionUiAuth {
    node: Arc<Node>,
}

#[async_trait]
impl ChUiAuthenticator for SessionUiAuth {
    async fn authenticate(&self, headers: &HeaderMap) -> Result<UiPrincipal, Response> {
        require_ch_api_session(&self.node, headers).await
    }
}

/// The engine handle when one is open. `None` means the console is absent.
pub fn engine(node: &Arc<Node>) -> Option<SharedColumnarOps> {
    node.columnar.read().ok().and_then(|slot| slot.clone())
}

/// Whether this node should advertise and mount the ClickHouse console.
pub fn mounted(node: &Arc<Node>) -> bool {
    engine(node).is_some()
}

/// Build the console router. `None` when no engine is open.
pub fn console_router(node: &Arc<Node>) -> Option<Router<Arc<Node>>> {
    let columnar = engine(node)?;
    // Same identity store the ClickHouse port handlers are registered with
    // (`T252`); the console does not invent a shadow principal store. A
    // production-profile node uses the projected cluster principal store, so
    // the console cannot accept lab credentials.
    let cfg = node.config.load();
    let auth = if crate::production_profile(&cfg) {
        crate::handler::clickhouse::production_clickhouse_auth(
            Arc::clone(&node.principals),
            Arc::clone(&node.tenancy),
        )
    } else {
        crate::handler::clickhouse::bootstrap_clickhouse_auth()
    };
    let service = ChUiService::new(Arc::clone(&node.catalog), columnar)
        .with_auth(auth)
        .with_tenancy(Arc::clone(&node.tenancy))
        .with_config(ChUiConfig::default());
    let state = ChUiState::new(
        service,
        Arc::new(SessionUiAuth {
            node: Arc::clone(node),
        }),
    );
    Some(ch_ui_router(state))
}
