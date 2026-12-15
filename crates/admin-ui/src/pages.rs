//! HTML pages (maud) for cluster map, console, and the 018 admin shell.

use crate::shell::ShellSection;
use maud::{DOCTYPE, Markup, PreEscaped, html};

pub const SHELL_JS: &str = include_str!("assets/shell.js");
pub const SHELL_CSS: &str = include_str!("assets/shell.css");
pub const CASSANDRA_JS: &str = include_str!("assets/cassandra-ui.js");
pub const CASSANDRA_CSS: &str = include_str!("assets/cassandra-ui.css");

/// Shared console browse panels (`009`) for standalone and shell-hosted browse.
fn console_panels() -> Markup {
    html! {
        section class="panel" {
            h2 { "Create container" }
            p class="hint" { "Creates a typed container in a namespace (cluster admin)." }
            label class="field" {
                span { "Namespace" }
                input id="ns" type="text" value="acme" autocomplete="off";
            }
            label class="field" {
                span { "Container name" }
                input id="name" type="text" value="events" autocomplete="off";
            }
            label class="field" {
                span { "Type" }
                input id="ty" type="text" value="log_stream" autocomplete="off";
            }
            div class="row" {
                button id="create" type="button" { "Create" }
            }
        }
        section class="panel" {
            h2 { "Browse rows" }
            p class="hint" { "Reads from the namespace/container fields above." }
            div class="row" {
                button id="browse" type="button" { "Query" }
            }
            pre id="out" {}
        }
        section class="panel" {
            h2 { "Configuration" }
            label class="field" {
                span { "Scope" }
                select id="cfg-scope" {
                    option value="namespace" selected { "namespace" }
                    option value="cluster" { "cluster" }
                }
            }
            label class="field" {
                span { "Settings JSON" }
                textarea id="cfg-settings" rows="4" { "{\"labels\":{\"env\":\"dev\"}}" }
            }
            div class="row" {
                button id="cfg-load" class="secondary" type="button" { "Load" }
                button id="cfg-save" type="button" { "Apply" }
            }
            pre id="cfg-out" {}
        }
    }
}

fn shell_head(title: &str, extra_css: Option<&str>) -> Markup {
    html! {
        head {
            meta charset="utf-8";
            meta name="viewport" content="width=device-width, initial-scale=1";
            title { (title) }
            link rel="stylesheet" href="/ui/assets/ui.css";
            @if let Some(href) = extra_css {
                link rel="stylesheet" href=(href);
            }
        }
    }
}

fn app_header(active: &str) -> Markup {
    html! {
        header class="app" {
            span class="brand" { "SpaceStorage" }
            nav {
                a href="/ui/cluster" class=(if active == "cluster" { "active" } else { "" }) { "Cluster" }
                a href="/ui/console" class=(if active == "console" { "active" } else { "" }) { "Console" }
            }
        }
    }
}

/// Login: admin token → SessionToken via `/v1/auth/login`.
fn session_block() -> Markup {
    html! {
        section class="panel" id="login-panel" {
            h2 { "Log in" }
            p class="hint" {
                "Use the contents of "
                code { "admin.token" }
                ". Docker lab: "
                code { "docker compose exec db-a cat /etc/spacestorage/secrets/admin.token" }
            }
            div class="row" {
                input id="admin-tok" type="password" placeholder="paste admin.token here" autocomplete="off";
                button id="login" type="button" { "Log in" }
                span id="login-status" class="muted" {}
            }
            details {
                summary { "Advanced: paste session token" }
                div class="row" {
                    input id="tok" type="password" placeholder="SessionToken from /v1/auth/login" autocomplete="off";
                    button id="save-tok" class="secondary" type="button" { "Save session" }
                }
            }
        }
    }
}

fn session_script() -> PreEscaped<&'static str> {
    PreEscaped(
        r#"(function(){
  function save(t){try{sessionStorage.setItem('ss_token',t);}catch(e){}}
  function hasSession(){try{return!!sessionStorage.getItem('ss_token');}catch(e){return false;}}
  var panel=document.getElementById('login-panel');
  if(panel&&hasSession()){
    panel.querySelector('h2').textContent='Session';
    var hint=panel.querySelector('.hint');
    if(hint)hint.textContent='You are logged in. API calls use the saved session token.';
  }
  var saveBtn=document.getElementById('save-tok');
  if(saveBtn)saveBtn.onclick=function(){
    var v=document.getElementById('tok').value.trim();
    save(v);location.reload();
  };
  var loginBtn=document.getElementById('login');
  if(loginBtn)loginBtn.onclick=async function(){
    var admin=document.getElementById('admin-tok').value.trim();
    var status=document.getElementById('login-status');
    if(!admin){if(status)status.textContent='paste admin.token first';return;}
    if(status)status.textContent='signing in…';
    try{
      var r=await fetch('/v1/auth/login',{
        method:'POST',
        headers:{'Content-Type':'application/json','Authorization':'Bearer '+admin},
        body:'{}'
      });
      var j=await r.json();
      if(!r.ok){if(status)status.textContent=(j&&j.message)||('HTTP '+r.status);return;}
      save(j.token||'');
      if(status)status.textContent='ok';
      location.reload();
    }catch(e){if(status)status.textContent=String(e);}
  };
})();"#,
    )
}

pub fn cluster_map_html(interval_secs: u32) -> String {
    let markup: Markup = html! {
        (DOCTYPE)
        html {
            (shell_head("SpaceStorage — Cluster", None))
            body {
                (app_header("cluster"))
                main {
                    div id="map-status" class="banner need-login" {
                        h2 { "Loading…" }
                    }
                    (session_block())
                    div id="map" {}
                    p class="muted" { "Refreshes every " (interval_secs) "s while this tab is open." }
                }
                script src="/ui/assets/cluster-map.js" {}
                script {
                    (format!("window.SS_MAP_INTERVAL={interval_secs};"))
                    (session_script())
                }
            }
        }
    };
    markup.into_string()
}

fn shell_section_href(sec: ShellSection, default_href: &str, opts: &ShellOptions) -> String {
    if sec == ShellSection::Monitoring {
        opts.bound_namespace
            .as_ref()
            .map(|ns| format!("/ui/monitoring/namespaces/{ns}"))
            .unwrap_or_else(|| "/ui/monitoring".to_string())
    } else {
        default_href.to_string()
    }
}

fn shell_nav(active: ShellSection, opts: &ShellOptions) -> Markup {
    let mut links: Vec<(ShellSection, &'static str, Option<&'static str>)> = vec![
        (ShellSection::Overview, "/ui/overview", None),
        (ShellSection::Namespaces, "/ui/namespaces", None),
        (ShellSection::Nodes, "/ui/nodes", None),
        (ShellSection::Monitoring, "", Some("metrics_read")),
        (ShellSection::Jobs, "/ui/jobs", None),
        (ShellSection::Audit, "/ui/audit", Some("audit_read")),
        (ShellSection::Map, "/ui/map", Some("map")),
        (ShellSection::Browse, "/ui/browse", Some("browse")),
        (ShellSection::Cassandra, "/ui/cassandra", None),
    ];
    if opts.clickhouse {
        links.push((ShellSection::ClickHouse, "/ui/ch", None));
    }
    html! {
        nav class="shell-nav" aria-label="Console sections" hidden {
            @for (sec, href, aff) in links {
                @if crate::shell::section_allowed_for_scope_with_aff(sec, opts.scope, Some(&opts.nav_aff)) {
                    @if let Some(key) = aff {
                        a href=(shell_section_href(sec, href, opts)) class=(if sec == active { "active" } else { "" }) data-aff=(key) { (sec.label()) }
                    } @else {
                        a href=(shell_section_href(sec, href, opts)) class=(if sec == active { "active" } else { "" }) { (sec.label()) }
                    }
                }
            }
            @if opts.scope == "cluster" {
                span class="ss-nav-group-label" aria-hidden="true" { "Search console" }
                @for page in crate::shell::SEARCH_PAGES.iter().filter(|p| p.section.is_search_console()) {
                    a href=(page.section.href())
                        class=(if page.section == active { "active" } else { "" })
                        data-os-section=(page.section.id())
                        aria-current=(if page.section == active { "page" } else { "false" }) {
                        (page.section.label())
                    }
                }
            }
        }
    }
}

/// **403** HTML for a namespace session on a cluster-only section (`027`).
pub fn shell_refusal_html(message: &str, opts: &ShellOptions) -> String {
    let markup: Markup = html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                title { "Not available — SpaceStorage" }
                link rel="stylesheet" href="/ui/assets/shell.css";
                link rel="stylesheet" href="/ui/assets/ui.css";
            }
            body {
                header class="app" role="banner" {
                    span class="brand" { "SpaceStorage" }
                }
                (shell_nav(ShellSection::Overview, opts))
                main role="main" id="main" {
                    p class="panel err" { (message) }
                }
            }
        }
    };
    markup.into_string()
}

/// Breadcrumbs for the current path (`FR-OS-1614`).
fn breadcrumbs(section: ShellSection, path: &str) -> Markup {
    html! {
        nav class="ss-crumbs" aria-label="Breadcrumb" {
            ol {
                @for crumb in crate::shell::breadcrumbs(section, path) {
                    li {
                        @if let Some(href) = crumb.href {
                            a href=(href) { (crumb.label) }
                        } @else {
                            span aria-current="page" { (crumb.label) }
                        }
                    }
                }
            }
        }
    }
}

/// Markup for a search-console section: the real page when this build ships it
/// and the capability matrix backs it, otherwise the honest panel (`T209`).
fn search_console_page(section: ShellSection, path: &str) -> Markup {
    let detail = crate::shell::detail_id(section, path);
    let page = crate::shell::page_capability(section);
    let backed = page.map(|p| p.is_backed()).unwrap_or(false);
    if !backed {
        let rows = page
            .map(|p| {
                p.required
                    .iter()
                    .chain(p.notes.iter())
                    .map(|row| {
                        (
                            row.feature_id.to_string(),
                            row.capability.to_string(),
                            row.status.to_string(),
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let reason = page
            .map(|p| p.reason())
            .unwrap_or_else(|| "no capability record exists for this page".to_string());
        return html! {
            (crate::ui_components::unavailable_panel(
                "os-unavailable",
                section.label(),
                &rows,
            ))
            p class="hint" { "Reason: " (reason) "." }
        };
    }
    let panel = match section {
        ShellSection::Overview => crate::overview::search_overview_panel(),
        ShellSection::Nodes => match detail {
            Some(id) => crate::nodes::os_node_detail_panel(&id),
            None => crate::nodes::os_nodes_panel(),
        },
        ShellSection::Indices => match detail {
            Some(name) => {
                crate::search_index::os_index_detail_panel(&crate::search_index::url_decode(&name))
            }
            None => crate::search_index::os_indices_panel(),
        },
        ShellSection::Shards => crate::shards::os_shards_panel(),
        ShellSection::DataStreams => crate::data_management::os_data_streams_panel(),
        ShellSection::Ingest => crate::data_management::os_ingest_panel(),
        ShellSection::SearchWorkbench => crate::workbench::os_workbench_panel(),
        ShellSection::Discover => crate::discover::os_discover_panel(),
        ShellSection::Visualize => crate::visualize::os_visualize_panel(),
        ShellSection::Dashboards => crate::dashboards::os_dashboards_panel(),
        ShellSection::Snapshots => crate::cluster_ops::os_snapshots_panel(),
        ShellSection::Security => crate::security::os_security_panel(),
        ShellSection::Settings => crate::cluster_ops::os_settings_panel(),
        _ => crate::ui_components::unavailable_panel("os-unavailable", section.label(), &[]),
    };
    html! {
        (panel)
        (limitations_banner(page))
    }
}

/// The documented limitations of a page that ships on a `partial` row
/// (`FR-OS-1613`): a partial capability is never presented as complete.
fn limitations_banner(page: Option<&'static crate::shell::PageCapability>) -> Markup {
    let limitations = page.map(|p| p.limitations).unwrap_or_default();
    if limitations.is_empty() {
        return Markup::default();
    }
    html! {
        section class="ss-panel ss-panel--limits" id="os-limitations" aria-labelledby="os-limitations-title" {
            h2 id="os-limitations-title" { "Known limitations in this build" }
            ul class="ss-limits" {
                @for text in limitations {
                    li { (text) }
                }
            }
        }
    }
}

/// Search-console assets are loaded only for sections that host search panels.
fn search_console_assets() -> Markup {
    html! {
        link rel="stylesheet" href="/ui/assets/search-ui.css";
    }
}

/// Options that depend on what the running node actually mounts.
#[derive(Debug, Clone)]
pub struct ShellOptions {
    /// Whether the node has a ClickHouse engine and serves `/ui/ch`.
    pub clickhouse: bool,
    /// `cluster` or `namespace` (`027`).
    pub scope: &'static str,
    pub nav_aff: crate::shell::NavAffordances,
    /// Bound tenant name when `scope == "namespace"` (monitoring nav href).
    pub bound_namespace: Option<String>,
}

impl Default for ShellOptions {
    fn default() -> Self {
        Self {
            clickhouse: false,
            scope: "cluster",
            nav_aff: crate::shell::NavAffordances {
                metrics_read: true,
                audit_read: true,
                browse: true,
            },
            bound_namespace: None,
        }
    }
}

#[cfg(feature = "ch-ui")]
fn clickhouse_section() -> Markup {
    html! {
        link rel="stylesheet" href=(crate::clickhouse::ch_ui_style_href());
        (crate::clickhouse::ch_ui_panel())
        script src="/ui/assets/ch-ui.js" {}
    }
}

#[cfg(not(feature = "ch-ui"))]
fn clickhouse_section() -> Markup {
    html! {
        p class="muted" { "This build has no ClickHouse console." }
    }
}

/// Authenticated or login-only shell document (`contracts/shell-http.md`).
pub fn shell_html(data_path: &str, section: ShellSection) -> String {
    shell_html_with(data_path, section, &ShellOptions::default())
}

/// As [`shell_html`], but the nav and asset set follow what this node serves.
pub fn shell_html_with(data_path: &str, section: ShellSection, opts: &ShellOptions) -> String {
    // Every page that hosts search panels counts as a view of the console;
    // Overview and Nodes are shell pages that mount search panels.
    let hosts_search_panels = opts.scope == "cluster"
        && (section.is_search_console()
            || matches!(section, ShellSection::Overview | ShellSection::Nodes));
    if hosts_search_panels {
        crate::search_ui_metrics().record_page_view(section.id());
    }
    let markup: Markup = html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                title { (section.label()) " — SpaceStorage" }
                link rel="stylesheet" href="/ui/assets/shell.css";
                link rel="stylesheet" href="/ui/assets/ui.css";
                @if hosts_search_panels {
                    (search_console_assets())
                }
            }
            body data-path=(data_path) {
                a class="ss-skip" href="#main" { "Skip to content" }
                header class="app" role="banner" {
                    span class="brand" { "SpaceStorage" }
                    span id="principal-label" class="muted" {}
                    span id="scope-label" class="muted" {}
                    span id="session-expiry" class="muted" {}
                    span id="guard-outcome" class="muted" role="status" {}
                    button id="config-reload" type="button" class="secondary" hidden { "Reload config" }
                    button id="logout" type="button" class="secondary" { "Sign out" }
                }
                (shell_nav(section, opts))
                main role="main" id="main" data-os-section=(section.id()) {
                    noscript {
                        p { "This console has limited interactivity without JavaScript. Sign-in and navigation require the shell script." }
                    }
                    p id="section-refusal" class="panel err" hidden {}
                    section class="panel" id="login-panel" {
                        h2 { "Log in" }
                        p class="hint" {
                            "Use "
                            code { "admin.token" }
                            " with the button below. Session uses an HttpOnly cookie."
                        }
                        label class="field" {
                            span { "Admin token" }
                            input id="admin-tok" type="password" autocomplete="off";
                        }
                        div class="row" {
                            button id="login" type="button" { "Sign in" }
                            span id="login-status" class="muted" {}
                        }
                    }
                    section class="panel" id="section-mount" hidden {
                        (breadcrumbs(section, data_path))
                        h1 { (section.label()) }
                        @if section == ShellSection::Overview {
                            div class="row" {
                                button id="poll-pause" type="button" class="secondary" aria-pressed="false" { "Pause refresh" }
                                @if opts.scope == "cluster" {
                                    button id="os-overview-refresh" type="button" class="secondary" { "Refresh now" }
                                }
                            }
                            div id="overview-panel" {}
                            @if opts.scope == "cluster" {
                                (crate::overview::search_overview_panel())
                            }
                        } @else if section == ShellSection::Map {
                            div class="row" {
                                button id="poll-pause" type="button" class="secondary" aria-pressed="false" { "Pause refresh" }
                            }
                            div id="map-picker" class="row" hidden {}
                            div id="map-mount" class="map-mount" {}
                            div id="map" {}
                            div id="map-status" class="banner" {}
                            script src="/ui/assets/cluster-map.js" {}
                        } @else if section == ShellSection::Browse {
                            link rel="stylesheet" href="/ui/assets/console.css";
                            div id="browse-mount" class="browse-mount" {
                                (console_panels())
                            }
                            div id="console-status" class="banner" {}
                            script src="/ui/assets/console.js" {}
                        } @else if section == ShellSection::Cassandra {
                            link rel="stylesheet" href="/ui/assets/cassandra-ui.css";
                            div id="cassandra-mount" data-tab="overview" {}
                            div id="cassandra-status" class="banner" role="status" {}
                            script src="/ui/assets/cassandra-ui.js" {}
                        } @else if section == ShellSection::ClickHouse {
                            (clickhouse_section())
                        } @else if section == ShellSection::Jobs || section == ShellSection::Monitoring {
                            div class="row" {
                                button id="poll-pause" type="button" class="secondary" aria-pressed="false" { "Pause refresh" }
                            }
                            div id="section-panel" {}
                        } @else if section == ShellSection::Namespaces || section == ShellSection::Audit {
                            div class="row" {
                                button id="poll-pause" type="button" class="secondary" aria-pressed="false" { "Pause refresh" }
                            }
                            div id="section-panel" {}
                            p class="muted" { "Data for this section loads after session probe succeeds." }
                        } @else if section == ShellSection::Nodes {
                            div class="row" {
                                button id="poll-pause" type="button" class="secondary" aria-pressed="false" { "Pause refresh" }
                            }
                            div id="section-panel" {}
                            (search_console_page(section, data_path))
                        } @else {
                            (search_console_page(section, data_path))
                        }
                    }
                }
                (crate::ui_components::toast_region())
                script src="/ui/assets/shell.js" {}
                @if hosts_search_panels {
                    script src="/ui/assets/keyed.js" {}
                    script src="/ui/assets/search-ui.js" {}
                }
            }
        }
    };
    markup.into_string()
}

pub fn console_html() -> String {
    let markup: Markup = html! {
        (DOCTYPE)
        html {
            (shell_head("SpaceStorage — Console", Some("/ui/assets/console.css")))
            body {
                (app_header("console"))
                main {
                    div id="console-status" class="banner need-login" {
                        h2 { "Loading…" }
                    }
                    (session_block())
                    (console_panels())
                }
                script src="/ui/assets/console.js" {}
                script { (session_script()) }
            }
        }
    };
    markup.into_string()
}
