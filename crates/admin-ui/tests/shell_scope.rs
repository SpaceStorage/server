//! Namespace shell narrowing (018 T031).

#[test]
fn namespace_path_refusal() {
    use spacestorage_admin_ui::shell::check_namespace_path;
    assert!(check_namespace_path("/ui/overview", "namespace", &["acme".into()]).is_ok());
    assert!(check_namespace_path("/ui/namespaces/acme", "namespace", &["acme".into()]).is_ok());
    assert!(check_namespace_path("/ui/namespaces/other", "namespace", &["acme".into()]).is_err());
    assert!(check_namespace_path("/ui/namespaces/other", "cluster", &[]).is_ok());
}

#[test]
fn section_scope_gate() {
    use spacestorage_admin_ui::shell::{
        section_allowed_for_scope, section_allowed_for_scope_with_aff, NavAffordances, ShellSection,
    };
    assert!(section_allowed_for_scope(ShellSection::Overview, "namespace"));
    assert!(!section_allowed_for_scope(ShellSection::Audit, "namespace"));
    assert!(!section_allowed_for_scope(ShellSection::Nodes, "namespace"));
    assert!(!section_allowed_for_scope(ShellSection::Map, "namespace"));
    assert!(!section_allowed_for_scope(ShellSection::Jobs, "namespace"));
    let aff = NavAffordances {
        audit_read: true,
        metrics_read: false,
        browse: true,
    };
    assert!(section_allowed_for_scope_with_aff(
        ShellSection::Audit,
        "namespace",
        Some(&aff)
    ));
}

#[test]
fn namespace_shell_nav_omits_cluster_sections() {
    use spacestorage_admin_ui::pages::{shell_html_with, ShellOptions};
    use spacestorage_admin_ui::shell::{NavAffordances, ShellSection};
    let opts = ShellOptions {
        clickhouse: false,
        scope: "namespace",
        nav_aff: NavAffordances {
            metrics_read: true,
            audit_read: false,
            browse: true,
        },
        bound_namespace: Some("acme".into()),
    };
    let html = shell_html_with("/ui/overview", ShellSection::Overview, &opts);
    assert!(!html.contains("href=\"/ui/nodes\""));
    assert!(!html.contains("href=\"/ui/map\""));
    assert!(!html.contains("href=\"/ui/jobs\""));
    assert!(!html.contains("href=\"/ui/cassandra\""));
    assert!(!html.contains("href=\"/ui/indices\""));
    assert!(!html.contains("Search console"));
    assert!(html.contains("href=\"/ui/monitoring/namespaces/acme\""));
    assert!(!html.contains("href=\"/ui/monitoring\""));
}