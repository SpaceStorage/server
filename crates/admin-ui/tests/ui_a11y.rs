//! Static accessibility assertions for the search console (`023` T220, `T222`).
//!
//! There is no headless browser in this workspace, so this file checks what a
//! static document can prove: landmarks, language, labelled controls, a
//! freshness slot and an alert surface on every panel, chart accessibility
//! metadata, no colour literals in page code, and — the honesty check — that
//! every rendered button is wired to the script that talks to the server.
//!
//! It does **not** prove anything that needs a browser: axe, 360 px layout and
//! 200 % zoom are recorded as not run in
//! `specs/023-opensearch/artifacts/regression-fence.md`.

use spacestorage_admin_ui::pages::shell_html;
use spacestorage_admin_ui::shell::ShellSection;

const SEARCH_UI: &str = include_str!("../src/assets/search-ui.js");
const SEARCH_CSS: &str = include_str!("../src/assets/search-ui.css");
const KEYED: &str = include_str!("../src/assets/keyed.js");

/// One row per console page, including a detail route.
const PAGES: &[(&str, ShellSection)] = &[
    ("/ui/overview", ShellSection::Overview),
    ("/ui/nodes", ShellSection::Nodes),
    ("/ui/nodes/n-1", ShellSection::Nodes),
    ("/ui/indices", ShellSection::Indices),
    ("/ui/indices/orders", ShellSection::Indices),
    ("/ui/shards", ShellSection::Shards),
    ("/ui/data-streams", ShellSection::DataStreams),
    ("/ui/ingest", ShellSection::Ingest),
    ("/ui/search", ShellSection::SearchWorkbench),
    ("/ui/discover", ShellSection::Discover),
    ("/ui/visualize", ShellSection::Visualize),
    ("/ui/dashboards", ShellSection::Dashboards),
    ("/ui/snapshots", ShellSection::Snapshots),
    ("/ui/security", ShellSection::Security),
    ("/ui/settings", ShellSection::Settings),
];

/// Buttons the shell script owns, not the page script.
const SHELL_BUTTONS: &[&str] = &["login", "logout", "config-reload", "poll-pause"];

fn page(path: &str, section: ShellSection) -> String {
    shell_html(path, section)
}

/// Every `<button …>` opening tag in the document.
fn button_tags(markup: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = markup;
    while let Some(start) = rest.find("<button") {
        let tail = &rest[start..];
        let end = tail.find('>').map(|i| i + 1).unwrap_or(tail.len());
        out.push(&tail[..end]);
        rest = &tail[end..];
    }
    out
}

/// Every `<input …>` opening tag in the document.
fn input_tags(markup: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = markup;
    while let Some(start) = rest.find("<input") {
        let tail = &rest[start..];
        let end = tail.find('>').map(|i| i + 1).unwrap_or(tail.len());
        out.push(&tail[..end]);
        rest = &tail[end..];
    }
    out
}

/// True when `tag` sits inside a `<label>` that already carries its visible
/// text in a `<span>`. The shell uses that wrapping pattern instead of `for=`.
fn wrapped_in_labelled_field(markup: &str, tag: &str) -> bool {
    let start = tag.as_ptr() as usize - markup.as_ptr() as usize;
    let before = &markup[..start];
    let open = before.rfind("<label");
    let close = before.rfind("</label");
    match (open, close) {
        (Some(open), Some(close)) if open < close => false,
        (Some(open), _) => before[open..].contains("<span"),
        _ => false,
    }
}

fn attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let needle = format!("{name}=\"");
    let start = tag.find(&needle)? + needle.len();
    let rest = &tag[start..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

#[test]
fn every_page_has_the_document_landmarks() {
    for (path, section) in PAGES {
        let markup = page(path, *section);
        assert!(markup.contains("<html lang=\"en\">"), "{path} has no language");
        assert!(
            markup.contains("class=\"ss-skip\" href=\"#main\""),
            "{path} has no skip link"
        );
        assert!(markup.contains("id=\"main\""), "{path} has no main landmark");
        assert!(markup.contains("<main role=\"main\""), "{path} main has no role");
        assert_eq!(
            markup.matches("<h1").count(),
            1,
            "{path} must have exactly one h1"
        );
        assert!(
            markup.contains("aria-label=\"Breadcrumb\""),
            "{path} has no breadcrumb label"
        );
        assert!(
            markup.contains("aria-label=\"Console sections\""),
            "{path} has no navigation label"
        );
        assert!(
            markup.contains("<meta name=\"viewport\""),
            "{path} has no viewport meta"
        );
        assert!(
            markup.contains("<noscript>"),
            "{path} has no honest no-script notice"
        );
        assert!(
            markup.contains("aria-current=\"page\""),
            "{path} does not mark the current page"
        );
    }
}

#[test]
fn every_control_is_typed_labelled_and_reachable() {
    for (path, section) in PAGES {
        let markup = page(path, *section);
        for tag in button_tags(&markup) {
            assert!(
                attr(tag, "type").is_some(),
                "{path}: a button has no type attribute: {tag}"
            );
        }
        for tag in input_tags(&markup) {
            let id = attr(tag, "id").unwrap_or_else(|| panic!("{path}: an input has no id: {tag}"));
            assert!(
                attr(tag, "type").is_some(),
                "{path}: input {id} has no type"
            );
            let label = format!("for=\"{id}\"");
            assert!(
                markup.contains(&label)
                    || attr(tag, "aria-label").is_some()
                    || wrapped_in_labelled_field(&markup, tag),
                "{path}: input {id} has no associated label"
            );
        }
    }
}

#[test]
fn every_panel_reports_freshness_and_offers_an_alert_surface() {
    for (path, section) in PAGES {
        let markup = page(path, *section);
        assert!(
            markup.matches("class=\"ss-fresh\"").count() >= 1,
            "{path} has no freshness slot"
        );
        assert!(
            markup.contains("role=\"status\"") && markup.contains("aria-live=\"polite\""),
            "{path} has no assertive freshness announcement"
        );
        assert!(
            markup.contains("role=\"alert\""),
            "{path} has no alert surface for a server refusal"
        );
        assert!(
            markup.contains("ss-error"),
            "{path} has no error surface element"
        );
    }
}

#[test]
fn no_rendered_button_is_dead() {
    for (path, section) in PAGES {
        let markup = page(path, *section);
        for tag in button_tags(&markup) {
            let Some(id) = attr(tag, "id") else {
                // Closing buttons carry `data-ss-close`; the page script binds them.
                assert!(
                    attr(tag, "data-ss-close").is_some(),
                    "{path}: an unlabelled button has neither id nor data-ss-close: {tag}"
                );
                continue;
            };
            if SHELL_BUTTONS.contains(&id) {
                continue;
            }
            assert!(
                SEARCH_UI.contains(&format!("'{id}'")),
                "{path}: button #{id} is not wired by search-ui.js"
            );
        }
    }
}

#[test]
fn charts_are_named_have_a_table_twin_and_respect_reduced_motion() {
    for needle in [
        "role: 'img'",
        "'aria-label': label",
        "tableTwin",
        "Table twin",
        "chartTable",
        "prefers-reduced-motion",
    ] {
        let found = SEARCH_UI.contains(needle) || SEARCH_CSS.contains(needle);
        assert!(found, "no chart or motion guard carries {needle}");
    }
    assert!(
        !SEARCH_UI.contains("document.createElement('svg')"),
        "an SVG must be created in the SVG namespace, not as an HTML element"
    );
    assert!(
        KEYED.contains("createElementNS") && KEYED.contains("SVG_NS"),
        "keyed.js cannot build an SVG subtree"
    );
    for needle in [".ss-chart", ".ss-chart-label", ".ss-dash-grid", ".ss-panel--limits"] {
        assert!(SEARCH_CSS.contains(needle), "search-ui.css has no {needle}");
    }
}

#[test]
fn page_code_uses_tokens_never_colour_literals() {
    let sources: &[(&str, &str)] = &[
        ("data_management.rs", include_str!("../src/data_management.rs")),
        ("workbench.rs", include_str!("../src/workbench.rs")),
        ("discover.rs", include_str!("../src/discover.rs")),
        ("visualize.rs", include_str!("../src/visualize.rs")),
        ("dashboards.rs", include_str!("../src/dashboards.rs")),
        ("cluster_ops.rs", include_str!("../src/cluster_ops.rs")),
        ("security.rs", include_str!("../src/security.rs")),
        ("search-ui.css", SEARCH_CSS),
    ];
    for (name, source) in sources {
        for line in source.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*') {
                continue;
            }
            assert!(
                !trimmed.contains("rgb(") && !trimmed.contains("rgba("),
                "{name} carries an rgb() literal: {trimmed}"
            );
            let hash = trimmed.find('#');
            if let Some(index) = hash {
                let tail = &trimmed[index + 1..];
                let hex: String = tail.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
                assert!(
                    hex.len() != 3 && hex.len() != 6 && hex.len() != 8,
                    "{name} carries a colour literal: {trimmed}"
                );
            }
        }
    }
}

#[test]
fn disabled_controls_keep_their_reason_on_screen() {
    let shards = page("/ui/shards", ShellSection::Shards);
    assert!(shards.contains("id=\"os-reroute-apply\" disabled"));
    assert!(shards.contains("aria-describedby=\"os-reroute-reason\""));
    assert!(
        SEARCH_CSS.contains("main button:disabled"),
        "a disabled control would be hidden instead of explained"
    );
    assert!(
        SEARCH_UI.contains("setRerouteReason"),
        "the disabled reason is not updated from the server answer"
    );
}

#[test]
fn destructive_actions_confirm_before_they_run() {
    for (path, section) in PAGES {
        let markup = page(path, *section);
        for tag in button_tags(&markup) {
            let classes = attr(tag, "class").unwrap_or("");
            if !classes.contains("danger") {
                continue;
            }
            assert!(
                markup.contains("role=\"dialog\"") && markup.contains("aria-modal=\"true\""),
                "{path}: a destructive control has no confirmation dialog"
            );
        }
    }
    let streams = page("/ui/data-streams", ShellSection::DataStreams);
    assert!(streams.contains("id=\"os-stream-delete-dialog\""));
    assert!(streams.contains("This cannot be undone"));
    let snapshots = page("/ui/snapshots", ShellSection::Snapshots);
    assert!(snapshots.contains("id=\"os-snap-delete-dialog\""));
}
