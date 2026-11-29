//! Namespace-scoped label-selector routing rules plus the declared default
//! (`021` T105/T112; FR-117/SC-013; contracts/prometheus-http §4).
//!
//! Rules are evaluated **in declaration order** and the first match wins; a
//! series that matches no rule is served by the declared default, and a request
//! with neither a matching rule nor a default is refused
//! `RouteNotFound { namespace }` with nothing stored. A remote write whose
//! series resolve to different containers is refused `AmbiguousRoute` because
//! one request maps to exactly one container.
//!
//! Two rules with the same canonical selector but different containers are
//! refused **at declaration**, naming both rules: silently picking one would
//! make the route depend on rule order in a way the operator did not declare.
//!
//! The rules are namespace-scoped. The namespace itself is credential-bound
//! ([`spacestorage_protocol_core::bind_credential_namespace`]) and never comes
//! from the path, the query string or a tenant header.

use std::collections::BTreeSet;

use spacestorage_timeseries::model::container::{
    ContainerDescription, ContainerRoutingDescription, RoutingRuleReport,
};
use spacestorage_timeseries::{Labels, Matcher, TimeseriesError};

/// One declared routing rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutingRule {
    /// The rule's declared name, used in refusals and reports.
    pub name: String,
    /// The container a matching series is served by.
    pub container: String,
    /// The selector as declared (`{job="app"}` or `job="app"`).
    pub selector: String,
    matchers: Vec<Matcher>,
}

impl RoutingRule {
    /// Parse and validate a declared rule. A selector with no matcher is
    /// refused: it would route everything and defeat the point of a rule.
    pub fn new(
        name: impl Into<String>,
        container: impl Into<String>,
        selector: impl AsRef<str>,
    ) -> Result<Self, TimeseriesError> {
        let name = name.into();
        let container = container.into();
        if container.trim().is_empty() {
            return Err(TimeseriesError::InvalidName {
                element: "routing_rule_container".into(),
                name: name.clone(),
                reason: "a rule must name a container".into(),
            });
        }
        let selector = selector.as_ref().trim().to_string();
        let matchers = parse_selector(&selector)?;
        Ok(Self {
            name,
            container,
            selector,
            matchers,
        })
    }

    /// Whether a concrete series is served by this rule.
    pub fn matches(&self, labels: &Labels) -> bool {
        self.matchers.iter().all(|matcher| matcher.matches(labels))
    }

    /// Whether a request selector is at least as narrow as this rule on every
    /// label the rule constrains.
    ///
    /// A read request has no series yet, so it is routed by implication: the
    /// request is routed to this rule when it carries each of the rule's
    /// matchers with the same operator and value. A request that adds further
    /// constraints still belongs to the rule; one that weakens or contradicts a
    /// rule matcher does not.
    pub fn implied_by(&self, request: &[Matcher]) -> bool {
        self.matchers
            .iter()
            .all(|rule_matcher| request.iter().any(|matcher| matcher == rule_matcher))
    }

    /// The canonical form of the selector: matchers sorted by `(name, op,
    /// value)`, independent of declaration order and spacing. Two rules with the
    /// same canonical form select the same series.
    pub fn canonical_selector(&self) -> String {
        let mut parts: Vec<String> = self
            .matchers
            .iter()
            .map(|matcher| {
                format!(
                    "{}{}\"{}\"",
                    matcher.name,
                    matcher.op.as_str(),
                    matcher.value
                )
            })
            .collect();
        parts.sort();
        format!("{{{}}}", parts.join(","))
    }
}

/// Parse a Prometheus label selector: `{a="b", c=~"d"}` or `a="b", c=~"d"`.
///
/// Commas inside a quoted value are not separators, so
/// `{route=~"a,b"}` stays one matcher.
fn parse_selector(text: &str) -> Result<Vec<Matcher>, TimeseriesError> {
    let inner = text
        .trim()
        .strip_prefix('{')
        .and_then(|rest| rest.strip_suffix('}'))
        .unwrap_or_else(|| text.trim());
    let parts = split_matchers(inner);
    if parts.is_empty() {
        return Err(TimeseriesError::InvalidMatcher {
            matcher: text.to_string(),
            reason: "a routing selector needs at least one matcher".into(),
        });
    }
    parts
        .into_iter()
        .map(|part| Matcher::parse(part.as_str()))
        .collect()
}

/// Render a series for a refusal: `metric{label="value",…}` without `__name__`.
fn render_series(labels: &Labels) -> String {
    let pairs: Vec<String> = labels
        .iter()
        .filter(|(name, _)| *name != "__name__")
        .map(|(name, value)| format!("{name}=\"{value}\""))
        .collect();
    format!(
        "{}{{{}}}",
        labels.metric_name().unwrap_or("<no-name>"),
        pairs.join(",")
    )
}

/// Split on top-level commas, respecting single and double quotes.
fn split_matchers(inner: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for character in inner.chars() {
        match quote {
            Some(open) => {
                current.push(character);
                if character == open {
                    quote = None;
                }
            }
            None => match character {
                '"' | '\'' => {
                    quote = Some(character);
                    current.push(character);
                }
                ',' => {
                    if !current.trim().is_empty() {
                        parts.push(current.trim().to_string());
                    }
                    current.clear();
                }
                other => current.push(other),
            },
        }
    }
    if !current.trim().is_empty() {
        parts.push(current.trim().to_string());
    }
    parts
}

/// The ordered rule set plus the declared default, scoped to one namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutingTable {
    namespace: String,
    rules: Vec<RoutingRule>,
    default_container: Option<String>,
}

impl RoutingTable {
    /// Declare a routing table. Duplicate canonical selectors targeting
    /// different containers are refused naming both rules; an empty rule set
    /// with no default is legal (it simply refuses every request by name).
    pub fn new(
        namespace: impl Into<String>,
        rules: Vec<RoutingRule>,
        default_container: Option<String>,
    ) -> Result<Self, TimeseriesError> {
        let namespace = namespace.into();
        for (index, rule) in rules.iter().enumerate() {
            for other in &rules[index + 1..] {
                if rule.container != other.container
                    && rule.canonical_selector() == other.canonical_selector()
                {
                    return Err(TimeseriesError::AmbiguousRoute {
                        container: namespace,
                        candidates: format!(
                            "rule \"{}\" and rule \"{}\" both declare selector {}",
                            rule.name,
                            other.name,
                            rule.canonical_selector()
                        ),
                    });
                }
            }
        }
        Ok(Self {
            namespace,
            rules,
            default_container,
        })
    }

    /// A table with only the declared default (the simplest legal config).
    pub fn default_only(
        namespace: impl Into<String>,
        default_container: impl Into<String>,
    ) -> Self {
        Self {
            namespace: namespace.into(),
            rules: Vec::new(),
            default_container: Some(default_container.into()),
        }
    }

    /// An empty table: every request is refused `RouteNotFound`.
    pub fn empty(namespace: impl Into<String>) -> Self {
        Self {
            namespace: namespace.into(),
            rules: Vec::new(),
            default_container: None,
        }
    }

    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    pub fn rules(&self) -> &[RoutingRule] {
        &self.rules
    }

    pub fn default_container(&self) -> Option<&str> {
        self.default_container.as_deref()
    }

    /// The containers a declared route can name, in declaration order.
    pub fn containers(&self) -> Vec<String> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for container in self
            .rules
            .iter()
            .map(|rule| rule.container.clone())
            .chain(self.default_container.clone())
        {
            if seen.insert(container.clone()) {
                out.push(container);
            }
        }
        out
    }

    /// Route one concrete series: declaration order, first match, then the
    /// declared default.
    pub fn resolve_series(&self, labels: &Labels) -> Result<String, TimeseriesError> {
        for rule in &self.rules {
            if rule.matches(labels) {
                return Ok(rule.container.clone());
            }
        }
        self.default_container
            .clone()
            .ok_or_else(|| TimeseriesError::RouteNotFound {
                container: self.namespace.clone(),
            })
    }

    /// Route a read request by its selector, then the declared default.
    pub fn resolve_request(&self, matchers: &[Matcher]) -> Result<String, TimeseriesError> {
        for rule in &self.rules {
            if rule.implied_by(matchers) {
                return Ok(rule.container.clone());
            }
        }
        self.default_container
            .clone()
            .ok_or_else(|| TimeseriesError::RouteNotFound {
                container: self.namespace.clone(),
            })
    }

    /// Route a whole remote-write batch. Every series must resolve to the same
    /// container; otherwise the request is refused `AmbiguousRoute` naming the
    /// series, and nothing is stored (`021` §4).
    pub fn resolve_batch(
        &self,
        series: impl IntoIterator<Item = Labels>,
    ) -> Result<String, TimeseriesError> {
        let mut resolved: Vec<(String, String)> = Vec::new();
        for labels in series {
            let container = self.resolve_series(&labels)?;
            resolved.push((container, render_series(&labels)));
        }
        let mut containers: Vec<&str> = Vec::new();
        for (container, _) in &resolved {
            if !containers.iter().any(|seen| seen == container) {
                containers.push(container);
            }
        }
        if containers.len() > 1 {
            return Err(TimeseriesError::AmbiguousRoute {
                container: self.namespace.clone(),
                candidates: resolved
                    .into_iter()
                    .map(|(container, series)| format!("{container}:{series}"))
                    .collect::<Vec<_>>()
                    .join(";"),
            });
        }
        containers
            .pop()
            .map(str::to_string)
            .ok_or_else(|| TimeseriesError::RouteNotFound {
                container: self.namespace.clone(),
            })
    }

    /// The effective rules, in declaration order, followed by the declared
    /// default (`021` T112).
    pub fn effective_rules(&self) -> Vec<RoutingRuleReport> {
        let mut rules: Vec<RoutingRuleReport> = self
            .rules
            .iter()
            .map(|rule| RoutingRuleReport {
                name: rule.name.clone(),
                selector: rule.selector.clone(),
                container: rule.container.clone(),
                default: false,
            })
            .collect();
        if let Some(default) = &self.default_container {
            rules.push(RoutingRuleReport {
                name: "<default>".into(),
                selector: String::new(),
                container: default.clone(),
                default: true,
            });
        }
        rules
    }

    /// The routing view for one served request (`021` T112).
    pub fn describe_serving(
        &self,
        serving_container: impl Into<String>,
    ) -> ContainerRoutingDescription {
        ContainerRoutingDescription {
            namespace: self.namespace.clone(),
            serving_container: serving_container.into(),
            default_container: self.default_container.clone(),
            rules: self.effective_rules(),
        }
    }

    /// Annotate a container description with the routing view that served it.
    pub fn describe_container(
        &self,
        description: ContainerDescription,
        serving_container: impl Into<String>,
    ) -> ContainerDescription {
        let routing = self.describe_serving(serving_container);
        description.with_routing(routing)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(pairs: &[(&str, &str)]) -> Labels {
        Labels::new(
            pairs
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).to_string())),
        )
        .unwrap()
    }

    fn table() -> RoutingTable {
        RoutingTable::new(
            "metrics",
            vec![
                RoutingRule::new("app", "app_metrics", r#"{job="app"}"#).unwrap(),
                RoutingRule::new("infra", "infra_metrics", r#"{job=~"node|kubelet"}"#).unwrap(),
            ],
            Some("metrics".into()),
        )
        .unwrap()
    }

    /// T105: declaration order, first match wins, then the declared default.
    #[test]
    fn t105_rules_are_evaluated_in_order_and_the_default_is_last() {
        let table = table();
        assert_eq!(
            table.resolve_series(&labels(&[("job", "app")])).unwrap(),
            "app_metrics"
        );
        assert_eq!(
            table
                .resolve_series(&labels(&[("job", "kubelet")]))
                .unwrap(),
            "infra_metrics"
        );
        assert_eq!(
            table.resolve_series(&labels(&[("job", "other")])).unwrap(),
            "metrics"
        );
        // First match wins, even when a later rule would also match.
        let shadowed = RoutingTable::new(
            "metrics",
            vec![
                RoutingRule::new("broad", "first", r#"{job=~".+"}"#).unwrap(),
                RoutingRule::new("narrow", "second", r#"{job="app"}"#).unwrap(),
            ],
            None,
        )
        .unwrap();
        assert_eq!(
            shadowed.resolve_series(&labels(&[("job", "app")])).unwrap(),
            "first"
        );
    }

    /// T105: no rule and no default is `RouteNotFound { namespace }`.
    #[test]
    fn t105_no_match_and_no_default_is_route_not_found() {
        let table = RoutingTable::new(
            "metrics",
            vec![RoutingRule::new("app", "app_metrics", r#"{job="app"}"#).unwrap()],
            None,
        )
        .unwrap();
        let error = table
            .resolve_series(&labels(&[("job", "other")]))
            .unwrap_err();
        match error {
            TimeseriesError::RouteNotFound { container } => assert_eq!(container, "metrics"),
            other => panic!("expected RouteNotFound, got {other:?}"),
        }
    }

    /// T105: one request may not straddle containers.
    #[test]
    fn t105_a_batch_on_two_containers_is_ambiguous_and_names_the_series() {
        let table = table();
        let error = table
            .resolve_batch([
                labels(&[("__name__", "a"), ("job", "app")]),
                labels(&[("__name__", "b"), ("job", "kubelet")]),
            ])
            .unwrap_err();
        match error {
            TimeseriesError::AmbiguousRoute {
                container,
                candidates,
            } => {
                assert_eq!(container, "metrics");
                assert!(candidates.contains("a{"), "{candidates}");
                assert!(candidates.contains("b{"), "{candidates}");
            }
            other => panic!("expected AmbiguousRoute, got {other:?}"),
        }
    }

    /// T105: duplicate canonical selectors with different containers are
    /// refused at declaration, naming both rules.
    #[test]
    fn t105_two_rules_with_one_selector_and_two_containers_are_refused() {
        let error = RoutingTable::new(
            "metrics",
            vec![
                RoutingRule::new("app", "app_metrics", r#"{job="app"}"#).unwrap(),
                RoutingRule::new("app2", "other_metrics", r#"{ job = "app" }"#).unwrap(),
            ],
            None,
        )
        .unwrap_err();
        assert!(matches!(error, TimeseriesError::AmbiguousRoute { .. }));
        let rendered = error.to_string();
        assert!(rendered.contains("app"), "{rendered}");
        assert!(rendered.contains("app2"), "{rendered}");
        assert!(rendered.contains("metrics"), "{rendered}");

        // Same selector, same container is deterministic and therefore legal.
        assert!(
            RoutingTable::new(
                "metrics",
                vec![
                    RoutingRule::new("app", "app_metrics", r#"{job="app"}"#).unwrap(),
                    RoutingRule::new("app2", "app_metrics", r#"{job="app"}"#).unwrap(),
                ],
                None,
            )
            .is_ok()
        );
    }

    /// T112: the effective rule set and the serving container are inspectable.
    #[test]
    fn t112_the_effective_rule_set_and_serving_container_are_reported() {
        let table = table();
        let rules = table.effective_rules();
        assert_eq!(rules.len(), 3);
        assert_eq!(rules[0].name, "app");
        assert_eq!(rules[1].name, "infra");
        assert!(rules[2].default);
        assert_eq!(rules[2].container, "metrics");

        let routing = table.describe_serving("app_metrics");
        assert_eq!(routing.namespace, "metrics");
        assert_eq!(
            routing.serving_rule().map(|rule| rule.name.as_str()),
            Some("app")
        );
        assert!(!routing.served_by_default());

        let default_routing = table.describe_serving("metrics");
        assert!(default_routing.served_by_default());
        assert_eq!(default_routing.serving_rule(), None);
    }

    /// T105: a read is routed by implication on the request's selectors.
    #[test]
    fn t105_a_read_is_routed_by_the_request_selector() {
        let table = table();
        let app = parse_selector(r#"{job="app"}"#).unwrap();
        assert_eq!(table.resolve_request(&app).unwrap(), "app_metrics");
        let narrower = parse_selector(r#"{job="app",host="h1"}"#).unwrap();
        assert_eq!(table.resolve_request(&narrower).unwrap(), "app_metrics");
        let other = parse_selector(r#"{job="api"}"#).unwrap();
        assert_eq!(table.resolve_request(&other).unwrap(), "metrics");
    }

    /// T105: a malformed or empty selector is refused at declaration.
    #[test]
    fn t105_a_selector_without_matchers_is_refused() {
        assert!(RoutingRule::new("bad", "c", "{}").is_err());
        assert!(RoutingRule::new("bad", "c", r#"{job=~"[}"#).is_err());
        assert!(RoutingRule::new("bad", "", r#"{job="a"}"#).is_err());
        // A comma inside a quoted value is not a matcher separator.
        let rule = RoutingRule::new("route", "c", r#"{route=~"a,b"}"#).unwrap();
        assert_eq!(rule.canonical_selector(), r#"{route=~"a,b"}"#);
    }
}
