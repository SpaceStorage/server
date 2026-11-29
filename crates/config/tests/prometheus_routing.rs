//! `021` T111 — `protocols.prometheus.routing` parse + validation.
//!
//! The routing table is namespace-scoped, ordered, first-match-wins and has at
//! most one declared default (`021` FR-117; contracts/prometheus-http §4).

use std::path::Path;

use spacestorage_config::{ConfigError, NodeConfig, ValidateOptions, parse_validate};

const BASE: &str = "disable admin;\ndisable admin-http;\n";

fn parse(text: &str) -> Result<NodeConfig, Vec<ConfigError>> {
    parse_validate(
        text,
        Path::new("prometheus-routing.conf"),
        &[],
        &["admin", "admin-http", "prometheus"],
        ValidateOptions::fixtures_offline(),
    )
    .map(|(cfg, _)| cfg)
}

fn routing(text: &str) -> Result<NodeConfig, Vec<ConfigError>> {
    parse(&format!("{BASE}{text}")).map_err(|errors| errors)
}

fn error_codes(errors: &[ConfigError]) -> Vec<&str> {
    errors.iter().map(|error| error.code.as_str()).collect()
}

/// T111: without a `protocols.prometheus` block the table is empty (every
/// request is then refused `RouteNotFound` by the handler).
#[test]
fn t111_prometheus_routing_defaults_to_empty() {
    let cfg = parse(BASE).expect("base config validates");
    assert_eq!(cfg.protocols.prometheus.routing.default_container, None);
    assert!(cfg.protocols.prometheus.routing.rules.is_empty());
    assert!(!cfg.protocols.prometheus.routing.default_repeated);
}

/// T111: rules keep declaration order and carry their container and selector.
#[test]
fn t111_rules_parse_in_declaration_order() {
    let cfg = routing(
        r#"protocols {
  prometheus {
    routing {
      default_container "metrics";
      rule "app" { container "app_metrics"; selector "{job=\"app\"}"; }
      rule "infra" { container "infra_metrics"; selector "{job=~\"node|kubelet\"}"; }
    }
  }
}
"#,
    )
    .expect("routing config validates");
    let routing = &cfg.protocols.prometheus.routing;
    assert_eq!(routing.default_container.as_deref(), Some("metrics"));
    assert_eq!(routing.rules.len(), 2);
    assert_eq!(routing.rules[0].name, "app");
    assert_eq!(routing.rules[0].container, "app_metrics");
    assert_eq!(routing.rules[0].selector, r#"{job="app"}"#);
    assert_eq!(routing.rules[1].name, "infra");
    assert_eq!(routing.rules[1].container, "infra_metrics");
    assert_eq!(routing.rules[1].selector, r#"{job=~"node|kubelet"}"#);
}

/// T111: two rules with the same canonical selector and different containers
/// are refused naming both — the order would be ambiguous.
#[test]
fn t111_a_duplicate_canonical_selector_is_refused_naming_both_rules() {
    let errors = routing(
        r#"protocols {
  prometheus {
    routing {
      rule "app" { container "app_metrics"; selector "{job=\"app\"}"; }
      rule "app2" { container "other_metrics"; selector "{ job = \"app\" }"; }
    }
  }
}
"#,
    )
    .expect_err("duplicate selectors must be refused");
    assert!(
        error_codes(&errors).contains(&"prometheus_routing_duplicate_selector"),
        "{errors:?}"
    );
    let rendered = errors
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rendered.contains("app"), "{rendered}");
    assert!(rendered.contains("app2"), "{rendered}");
    assert!(rendered.contains("app_metrics"), "{rendered}");
    assert!(rendered.contains("other_metrics"), "{rendered}");
}

/// T111: the same selector and the same container is deterministic and legal.
#[test]
fn t111_one_selector_with_one_container_may_be_declared_twice() {
    routing(
        r#"protocols {
  prometheus {
    routing {
      rule "app" { container "app_metrics"; selector "{job=\"app\"}"; }
      rule "app2" { container "app_metrics"; selector "{job=\"app\"}"; }
    }
  }
}
"#,
    )
    .expect("a deterministic duplicate is legal");
}

/// T111: at most one default container.
#[test]
fn t111_two_defaults_are_refused() {
    let errors = routing(
        r#"protocols {
  prometheus {
    routing {
      default_container "metrics";
      default_container "other";
    }
  }
}
"#,
    )
    .expect_err("two defaults must be refused");
    assert!(
        error_codes(&errors).contains(&"prometheus_routing_multiple_defaults"),
        "{errors:?}"
    );
}

/// T111: a malformed selector and an incomplete rule are named refusals.
#[test]
fn t111_invalid_and_incomplete_rules_are_named() {
    let errors = routing(
        r#"protocols {
  prometheus {
    routing {
      rule "broken" { container "c"; selector "{job=~\"[}"; }
      rule "missing" { selector "{job=\"app\"}"; }
      rule "empty" { container "c"; }
    }
  }
}
"#,
    )
    .expect_err("invalid rules must be refused");
    let codes = error_codes(&errors);
    assert!(
        codes.contains(&"prometheus_routing_invalid_selector"),
        "{errors:?}"
    );
    assert!(
        codes.contains(&"prometheus_routing_incomplete"),
        "{errors:?}"
    );
    let rendered = errors
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rendered.contains("broken"), "{rendered}");
    assert!(rendered.contains("missing"), "{rendered}");
    assert!(rendered.contains("empty"), "{rendered}");
}

/// T111: canonicalisation is independent of spacing and matcher order.
#[test]
fn t111_canonical_selector_ignores_order_and_spacing() {
    use spacestorage_config::model::canonical_prometheus_selector;

    assert_eq!(
        canonical_prometheus_selector(r#"{ job = "app" }"#).as_deref(),
        Some(r#"{job="app"}"#)
    );
    assert_eq!(
        canonical_prometheus_selector(r#"{b="2",a="1"}"#).as_deref(),
        Some(r#"{a="1",b="2"}"#)
    );
    assert_eq!(
        canonical_prometheus_selector(r#"{route=~"a,b"}"#).as_deref(),
        Some(r#"{route=~"a,b"}"#)
    );
    assert_eq!(canonical_prometheus_selector("{}"), None);
    assert_eq!(canonical_prometheus_selector(r#"{job=app}"#), None);
    // An unbalanced quote is not a selector; the handler's matcher parser is
    // the layer that validates the regex itself.
    assert_eq!(canonical_prometheus_selector(r#"{job=~"[}"#), None);
    assert_eq!(
        canonical_prometheus_selector(r#"{job=~"[a-z]+"}"#).as_deref(),
        Some(r#"{job=~"[a-z]+"}"#)
    );
}
