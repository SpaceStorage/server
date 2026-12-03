//! Keyed rendering, bounded polling and the page assets (`023` T208,
//! `FR-OS-1621`/`FR-OS-1622`).

use spacestorage_admin_ui::pages::shell_html;
use spacestorage_admin_ui::shell::ShellSection;

const KEYED: &str = include_str!("../src/assets/keyed.js");
const SEARCH_UI: &str = include_str!("../src/assets/search-ui.js");
const SEARCH_CSS: &str = include_str!("../src/assets/search-ui.css");

#[test]
fn keyed_renderer_never_replaces_the_view() {
    for source in [KEYED, SEARCH_UI] {
        assert!(
            !source.contains("innerHTML"),
            "a whole-view replacement would destroy focus, selection and scroll"
        );
    }
    for needle in [
        "__ssVnode",
        "keyedChildren",
        "sameKind",
        "data-ss-scroll",
        "preventScroll",
        "setSelectionRange",
    ] {
        assert!(KEYED.contains(needle), "keyed.js is missing {needle}");
    }
}

#[test]
fn poller_is_conditional_bounded_and_hidden_aware() {
    for needle in [
        "If-None-Match",
        "status === 304",
        "BASE_BACKOFF_MS = 2000",
        "MAX_BACKOFF_MS = 60000",
        "document.hidden",
        "visibilitychange",
        "response.status === 401",
        "response.status === 403",
        "self.backoff * 2",
    ] {
        assert!(KEYED.contains(needle), "keyed.js is missing {needle}");
    }
}

#[test]
fn search_pages_use_the_keyed_renderer_and_real_error_envelopes() {
    for needle in [
        "SSKeyed",
        "err.type",
        "err.reason",
        "root_cause",
        "/_cluster/reroute?dry_run=true",
        "hot_threads",
        "— stale",
    ] {
        assert!(SEARCH_UI.contains(needle), "search-ui.js is missing {needle}");
    }
    assert!(
        SEARCH_CSS.contains("main button:disabled"),
        "a disabled control must stay visible with its reason"
    );
}

#[test]
fn search_assets_load_only_where_the_panels_are() {
    let indices = shell_html("/ui/indices", ShellSection::Indices);
    assert!(indices.contains("/ui/assets/keyed.js"));
    assert!(indices.contains("/ui/assets/search-ui.js"));
    assert!(indices.contains("/ui/assets/search-ui.css"));

    let browse = shell_html("/ui/browse", ShellSection::Browse);
    assert!(!browse.contains("/ui/assets/keyed.js"));
    assert!(!browse.contains("/ui/assets/search-ui.js"));
}
