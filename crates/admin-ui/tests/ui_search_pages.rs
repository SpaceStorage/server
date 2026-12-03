//! Search-console pages and capability gating (`023` T209–T213,
//! `FR-OS-1603`–`FR-OS-1616`).

use spacestorage_admin_ui::pages::shell_html;
use spacestorage_admin_ui::shell::{
    page_capability, ShellSection, SEARCH_PAGES,
};
use spacestorage_search::capability::ROWS;

fn html(path: &str, section: ShellSection) -> String {
    shell_html(path, section)
}

#[test]
fn every_capability_ref_matches_the_search_registry() {
    for page in SEARCH_PAGES {
        for row in page.required.iter().chain(page.notes.iter()) {
            let registry = ROWS
                .iter()
                .find(|entry| entry.feature_id == row.feature_id)
                .unwrap_or_else(|| panic!("{} is not a capability row", row.feature_id));
            assert_eq!(
                registry.status.token(),
                row.status,
                "{} drifted from spacestorage_search::capability::ROWS",
                row.feature_id
            );
            assert!(
                !row.capability.is_empty(),
                "{} has no capability text",
                row.feature_id
            );
        }
    }
}

#[test]
fn shipped_pages_are_backed_and_unbuilt_pages_are_not() {
    for section in [
        ShellSection::Overview,
        ShellSection::Nodes,
        ShellSection::Indices,
        ShellSection::Shards,
        ShellSection::DataStreams,
        ShellSection::Ingest,
        ShellSection::SearchWorkbench,
        ShellSection::Discover,
        ShellSection::Visualize,
        ShellSection::Dashboards,
        ShellSection::Snapshots,
        ShellSection::Security,
        ShellSection::Settings,
    ] {
        let page = page_capability(section).expect("page record");
        assert!(page.is_backed(), "{section:?} should ship in this build");
        assert!(page.owner_task.is_none());
    }
    assert_eq!(SEARCH_PAGES.len(), 13, "the console has thirteen pages");
}

#[test]
fn a_page_on_a_partial_row_carries_its_limitation() {
    for section in [
        ShellSection::DataStreams,
        ShellSection::Visualize,
        ShellSection::Dashboards,
        ShellSection::Snapshots,
        ShellSection::Security,
    ] {
        let page = page_capability(section).expect("page record");
        let partial: Vec<_> = page.required.iter().filter(|row| row.is_partial()).collect();
        assert!(!partial.is_empty(), "{section:?} should declare a partial row");
        assert!(!page.limitations.is_empty(), "{section:?} should document it");
        for row in partial {
            assert!(
                page.limitations.iter().any(|text| text.contains(row.feature_id)),
                "{section:?} does not explain {}",
                row.feature_id
            );
        }
    }
}

#[test]
fn the_shell_links_every_search_page() {
    let markup = html("/ui/overview", ShellSection::Overview);
    for href in [
        "/ui/overview",
        "/ui/nodes",
        "/ui/indices",
        "/ui/shards",
        "/ui/data-streams",
        "/ui/ingest",
        "/ui/search",
        "/ui/discover",
        "/ui/visualize",
        "/ui/dashboards",
        "/ui/snapshots",
        "/ui/security",
        "/ui/settings",
    ] {
        assert!(markup.contains(&format!("href=\"{href}\"")), "nav misses {href}");
    }
}

#[test]
fn a_partial_page_prints_its_known_limitations() {
    let markup = html("/ui/visualize", ShellSection::Visualize);
    assert!(markup.contains("id=\"os-visualize\""));
    assert!(markup.contains("Known limitations in this build"));
    assert!(markup.contains("OS-D7-001"));
    assert!(!markup.contains("ss-unavailable"));
}

#[test]
fn every_search_page_renders_its_own_panel() {
    for (path, section, id) in [
        ("/ui/indices", ShellSection::Indices, "os-indices"),
        ("/ui/shards", ShellSection::Shards, "os-shards"),
        ("/ui/data-streams", ShellSection::DataStreams, "os-data-streams"),
        ("/ui/ingest", ShellSection::Ingest, "os-ingest"),
        ("/ui/search", ShellSection::SearchWorkbench, "os-workbench"),
        ("/ui/discover", ShellSection::Discover, "os-discover"),
        ("/ui/visualize", ShellSection::Visualize, "os-visualize"),
        ("/ui/dashboards", ShellSection::Dashboards, "os-dashboards"),
        ("/ui/snapshots", ShellSection::Snapshots, "os-snapshots"),
        ("/ui/security", ShellSection::Security, "os-security"),
        ("/ui/settings", ShellSection::Settings, "os-settings"),
    ] {
        let markup = html(path, section);
        assert!(markup.contains(&format!("id=\"{id}\"")), "{path} misses {id}");
        assert!(!markup.contains("ss-unavailable"), "{path} must not be unavailable");
    }
}

#[test]
fn overview_renders_skeletons_not_numbers() {
    let markup = html("/ui/overview", ShellSection::Overview);
    for id in [
        "os-overview-health-body",
        "os-overview-counts-body",
        "os-overview-capacity-body",
        "os-overview-topology-body",
        "os-overview-refresh",
    ] {
        assert!(markup.contains(id), "overview misses {id}");
    }
    assert!(markup.contains("os-overview-health-skeleton"));
    assert!(!markup.contains("number_of_nodes"));
}

#[test]
fn node_explorer_and_detail_are_wired() {
    let roster = html("/ui/nodes", ShellSection::Nodes);
    assert!(roster.contains("id=\"os-nodes-panel\""));
    assert!(roster.contains("id=\"os-nodes-q\""));
    assert!(roster.contains("id=\"os-nodes-refresh\""));

    let detail = html("/ui/nodes/n-1", ShellSection::Nodes);
    assert!(detail.contains("data-node-id=\"n-1\""));
    assert!(detail.contains("id=\"os-node-hot-threads\""));
    assert!(detail.contains("_nodes/hot_threads"));
}

#[test]
fn index_explorer_actions_target_real_routes() {
    let list = html("/ui/indices", ShellSection::Indices);
    assert!(list.contains("id=\"os-indices\""));
    assert!(list.contains("id=\"os-create-drawer\""));
    assert!(list.contains("id=\"os-indices-create-open\""));

    let detail = html("/ui/indices/orders", ShellSection::Indices);
    assert!(detail.contains("data-index-name=\"orders\""));
    for id in [
        "os-index-close",
        "os-index-open",
        "os-index-refresh-index",
        "os-index-flush",
        "os-index-forcemerge",
        "os-index-delete",
    ] {
        assert!(detail.contains(id), "index detail misses {id}");
    }
    assert!(detail.contains("id=\"os-index-delete-dialog\""));
}

#[test]
fn shard_reroute_is_disabled_until_the_server_answers() {
    let markup = html("/ui/shards", ShellSection::Shards);
    assert!(markup.contains("id=\"os-reroute-apply\" disabled"));
    assert!(markup.contains("aria-describedby=\"os-reroute-reason\""));
    assert!(markup.contains("dry_run=true"));
    assert!(markup.contains("id=\"os-shards-unassigned\""));
}
