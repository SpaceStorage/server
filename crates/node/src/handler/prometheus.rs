//! Node adapter for the Prometheus entrypoint (`021` T110; FR-070/R22).
//!
//! The adapter is a thin `Handler` over [`PrometheusHandler`]: it owns the
//! entrypoint's own port, the credential-bound namespace and the routing table
//! from `protocols.prometheus.routing`, and nothing else. The shared engine
//! registry is exposed through [`PrometheusPortHandler::registry`] so the node's
//! scheduled time-series tick (`crates/node/src/job_driver.rs`, `021` T151) runs
//! over exactly the engines this entrypoint serves. A request for an
//! unregistered container is a named `unavailable` refusal, never a silent empty
//! success.

use std::sync::Arc;

use async_trait::async_trait;
use spacestorage_config::NodeConfig;
use spacestorage_handler_prometheus::{
    EngineRegistry, PrometheusHandler, RoutingRule, RoutingTable,
};
use spacestorage_timeseries::TimeSeriesEngine;
use tokio_util::sync::CancellationToken;

use crate::handler::{ClientStream, Handler};

/// The complete-product Prometheus port.
pub struct PrometheusPortHandler {
    inner: PrometheusHandler,
}

impl PrometheusPortHandler {
    /// Build the adapter from the validated node configuration.
    pub fn from_config(cfg: &NodeConfig) -> Self {
        Self::from_config_with_registry(cfg, EngineRegistry::new())
    }

    /// Same as [`Self::from_config`], sharing the node's engine registry.
    pub fn from_config_with_registry(cfg: &NodeConfig, engines: EngineRegistry) -> Self {
        let namespace = cfg
            .namespaces
            .first()
            .map(|declared| declared.name.clone())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "default".into());
        let routing = routing_from_config(&cfg.protocols.prometheus.routing, &namespace);
        Self {
            inner: PrometheusHandler::new(namespace, routing, engines),
        }
    }

    /// Register a container engine for this entrypoint.
    ///
    /// Phase 9 provisions the real containers; the setter exists so a node test
    /// or the conformance harness can inject exactly the engine it wrote to.
    pub fn with_engine(self, container: impl Into<String>, engine: Arc<TimeSeriesEngine>) -> Self {
        self.inner.engines.insert(container, engine);
        self
    }

    pub fn handler(&self) -> &PrometheusHandler {
        &self.inner
    }

    /// The shared engine registry (`021` T151).
    ///
    /// The node's scheduled job tick and the entrypoint must see the same
    /// engines, so the registry is cloned out rather than rebuilt.
    pub fn registry(&self) -> EngineRegistry {
        self.inner.engines.clone()
    }
}

/// Translate a validated `protocols.prometheus.routing` declaration.
///
/// Configuration validation already refuses duplicate canonical selectors and
/// more than one default. A rule that still fails the stricter engine matcher
/// check (an invalid regex, say) is skipped with a log line instead of
/// preventing the node from booting; the remaining routes stay deterministic.
pub fn routing_from_config(
    decl: &spacestorage_config::model::PrometheusRoutingDecl,
    namespace: &str,
) -> RoutingTable {
    let mut rules = Vec::with_capacity(decl.rules.len());
    for rule in &decl.rules {
        match RoutingRule::new(rule.name.clone(), rule.container.clone(), &rule.selector) {
            Ok(parsed) => rules.push(parsed),
            Err(error) => {
                tracing::warn!(
                    rule = %rule.name,
                    selector = %rule.selector,
                    error = %error,
                    "ignoring a prometheus routing rule that does not parse"
                );
            }
        }
    }
    RoutingTable::new(namespace, rules, decl.default_container.clone()).unwrap_or_else(|error| {
        tracing::warn!(
            namespace,
            error = %error,
            "prometheus routing table refused; every request will be a named route refusal"
        );
        RoutingTable::empty(namespace)
    })
}

#[async_trait]
impl Handler for PrometheusPortHandler {
    fn name(&self) -> &str {
        spacestorage_handler_prometheus::HANDLER_NAME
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
        Some(super::client_dialect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_config::model::{
        PrometheusProtocolDecl, PrometheusRoutingDecl, PrometheusRoutingRuleDecl,
    };

    fn decl() -> PrometheusRoutingDecl {
        PrometheusRoutingDecl {
            default_container: Some("metrics".into()),
            rules: vec![
                PrometheusRoutingRuleDecl {
                    name: "app".into(),
                    container: "app_metrics".into(),
                    selector: r#"{job="app"}"#.into(),
                },
                PrometheusRoutingRuleDecl {
                    name: "bad".into(),
                    container: "c".into(),
                    selector: r#"{job=~"[}"#.into(),
                },
            ],
            default_repeated: false,
        }
    }

    /// T110: the adapter translates declared routes and keeps declaration order,
    /// skipping a rule the matcher parser refuses.
    #[test]
    fn t110_routing_is_translated_from_config() {
        let table = routing_from_config(&decl(), "metrics");
        assert_eq!(table.namespace(), "metrics");
        assert_eq!(table.rules().len(), 1);
        assert_eq!(table.rules()[0].name, "app");
        assert_eq!(table.default_container(), Some("metrics"));
    }

    /// T110: an empty configuration is an empty table, not a silent default.
    #[test]
    fn t110_an_empty_config_declares_no_route() {
        let table = routing_from_config(&PrometheusRoutingDecl::default(), "metrics");
        assert!(table.rules().is_empty());
        assert_eq!(table.default_container(), None);
        assert!(table.containers().is_empty());
        let _ = PrometheusProtocolDecl::default();
    }
}
