//! Design system for the `023` search console — tokens, components, style guide.
//!
//! `FR-OS-1601`/`FR-OS-1602`. Two rules hold this module together:
//!
//! * the **token table lives here**, not in the stylesheet. `assets/ui.css`
//!   carries a generated block between [`TOKENS_BEGIN`] and [`TOKENS_END`] that
//!   a test compares byte-for-byte with [`tokens_css`], so the published tokens
//!   and the CSS cannot drift.
//! * the **component catalogue lives here** too. Every component is a maud
//!   function whose class names come from this module, and the style guide
//!   (`specs/023-opensearch/artifacts/ui-style-guide.md`) is rendered from both
//!   tables by [`style_guide_markdown`] — never hand-written.
//!
//! No hardcoded color is allowed in page code (`FR-OS-1619`): a page uses
//! `class="ss-…"` from this catalogue and the CSS resolves it through `var()`.

use maud::{Markup, html};

/// Marks the generated token block inside `assets/ui.css`.
pub const TOKENS_BEGIN: &str = "/* BEGIN GENERATED TOKENS — ui_components::tokens_css */";
/// Closes the generated token block inside `assets/ui.css`.
pub const TOKENS_END: &str = "/* END GENERATED TOKENS */";

/// Declared JavaScript budget (`FR-OS-1625`), in bytes, over every asset this
/// crate ships. No asset is fetched at runtime: the browser downloads only what
/// `ui_asset` serves from `include_str!`.
///
/// Raised from 128 KiB when `T214`–`T219` shipped: thirteen console pages, the
/// document-API persistence for saved visualizations and dashboards, and the
/// inline-SVG chart primitives are served as one `search-ui.js` bundle. There is
/// still no runtime dependency and no CDN; the ceiling is the guard, not a goal.
pub const JS_BUDGET_BYTES: usize = 256 * 1024;

/// One design token: its CSS custom property, value and the group it documents.
#[derive(Debug, Clone, Copy)]
pub struct Token {
    /// CSS custom property, including the leading `--`.
    pub name: &'static str,
    /// The light-theme value.
    pub value: &'static str,
    /// The dark-theme value, when it differs.
    pub dark: Option<&'static str>,
    /// Documentation group (`color`, `space`, `type`, `elevation`, `radius`,
    /// `focus`, `motion`, `density`).
    pub group: &'static str,
    /// What a component author is expected to do with it.
    pub usage: &'static str,
}

const fn t(
    name: &'static str,
    value: &'static str,
    dark: Option<&'static str>,
    group: &'static str,
    usage: &'static str,
) -> Token {
    Token {
        name,
        value,
        dark,
        group,
        usage,
    }
}

/// Every token the stylesheet exposes. Order is the published order.
pub const TOKENS: &[Token] = &[
    // Color
    t(
        "--ss-bg",
        "#f7f6f2",
        Some("#101318"),
        "color",
        "page background",
    ),
    t(
        "--ss-surface",
        "#ffffff",
        Some("#171b22"),
        "color",
        "panel background",
    ),
    t(
        "--ss-surface-2",
        "#f0eee8",
        Some("#1e242d"),
        "color",
        "nested/raised surface, table header",
    ),
    t(
        "--ss-ink",
        "#16181d",
        Some("#e8eaf0"),
        "color",
        "primary text",
    ),
    t(
        "--ss-ink-muted",
        "#565d6b",
        Some("#a5adbd"),
        "color",
        "secondary text; still ≥ 4.5:1",
    ),
    t(
        "--ss-line",
        "#d9d6cf",
        Some("#333b48"),
        "color",
        "borders and rules",
    ),
    t(
        "--ss-accent",
        "#0b4fd1",
        Some("#8fb0ff"),
        "color",
        "links, focus, primary action",
    ),
    t(
        "--ss-accent-ink",
        "#ffffff",
        Some("#0d1017"),
        "color",
        "text on accent fill",
    ),
    t(
        "--ss-ok",
        "#17663a",
        Some("#79d29b"),
        "color",
        "health green / success",
    ),
    t(
        "--ss-warn",
        "#7a5b00",
        Some("#e3c266"),
        "color",
        "health yellow / caution",
    ),
    t(
        "--ss-bad",
        "#a01a1a",
        Some("#ff9c9c"),
        "color",
        "health red / failure",
    ),
    t(
        "--ss-info",
        "#0d4b7a",
        Some("#8fc9f0"),
        "color",
        "neutral information",
    ),
    t(
        "--ss-ok-soft",
        "#ddf2e5",
        Some("#12291c"),
        "color",
        "status pill fill",
    ),
    t(
        "--ss-warn-soft",
        "#f8eec6",
        Some("#2b2410"),
        "color",
        "status pill fill",
    ),
    t(
        "--ss-bad-soft",
        "#f9dede",
        Some("#2e1414"),
        "color",
        "status pill fill",
    ),
    t(
        "--ss-info-soft",
        "#ddebf6",
        Some("#12222e"),
        "color",
        "status pill fill",
    ),
    // Space (4 px ladder)
    t(
        "--ss-space-1",
        "0.25rem",
        None,
        "space",
        "icon/table gutter",
    ),
    t("--ss-space-2", "0.5rem", None, "space", "control gap"),
    t("--ss-space-3", "0.75rem", None, "space", "panel inner gap"),
    t("--ss-space-4", "1rem", None, "space", "panel padding"),
    t(
        "--ss-space-5",
        "1.5rem",
        None,
        "space",
        "section separation",
    ),
    t("--ss-space-6", "2rem", None, "space", "page padding"),
    // Type scale
    t(
        "--ss-font-sans",
        "\"IBM Plex Sans\", system-ui, -apple-system, \"Segoe UI\", sans-serif",
        None,
        "type",
        "body face",
    ),
    t(
        "--ss-font-mono",
        "\"IBM Plex Mono\", ui-monospace, SFMono-Regular, monospace",
        None,
        "type",
        "code/JSON editor, ids, sizes",
    ),
    t("--ss-text-xs", "0.75rem", None, "type", "table header caps"),
    t("--ss-text-sm", "0.85rem", None, "type", "secondary text"),
    t("--ss-text-md", "1rem", None, "type", "body"),
    t("--ss-text-lg", "1.15rem", None, "type", "panel title"),
    t("--ss-text-xl", "1.4rem", None, "type", "page title"),
    t("--ss-text-2xl", "1.9rem", None, "type", "single big metric"),
    t("--ss-leading", "1.45", None, "type", "line height"),
    // Elevation
    t(
        "--ss-elev-1",
        "0 1px 2px rgba(16,19,24,0.08)",
        Some("0 1px 2px rgba(0,0,0,0.6)"),
        "elevation",
        "panel",
    ),
    t(
        "--ss-elev-2",
        "0 4px 12px rgba(16,19,24,0.12)",
        Some("0 6px 18px rgba(0,0,0,0.7)"),
        "elevation",
        "drawer, dialog",
    ),
    t(
        "--ss-elev-3",
        "0 12px 28px rgba(16,19,24,0.18)",
        Some("0 14px 34px rgba(0,0,0,0.8)"),
        "elevation",
        "toast",
    ),
    // Radius
    t("--ss-radius-sm", "4px", None, "radius", "control"),
    t("--ss-radius-md", "6px", None, "radius", "panel"),
    t("--ss-radius-lg", "10px", None, "radius", "dialog"),
    t("--ss-radius-pill", "999px", None, "radius", "status pill"),
    // Focus ring
    t(
        "--ss-focus-width",
        "3px",
        None,
        "focus",
        "focus-visible outline width",
    ),
    t("--ss-focus-offset", "2px", None, "focus", "outline offset"),
    t(
        "--ss-focus-ring",
        "var(--ss-accent)",
        None,
        "focus",
        "outline color",
    ),
    // Motion
    t("--ss-motion-fast", "90ms", None, "motion", "hover/press"),
    t(
        "--ss-motion-base",
        "160ms",
        None,
        "motion",
        "drawer/dialog/toast",
    ),
    t(
        "--ss-ease",
        "cubic-bezier(.2,.7,.3,1)",
        None,
        "motion",
        "standard easing",
    ),
    // Density
    t(
        "--ss-row-pad-y",
        "0.45rem",
        None,
        "density",
        "comfortable table row",
    ),
    t(
        "--ss-row-pad-y-compact",
        "0.2rem",
        None,
        "density",
        "compact table row",
    ),
];

/// Colour pairs whose WCAG 2.2 AA ratio a test proves (`FR-OS-1617`).
/// `(foreground token, background token, minimum ratio)`.
pub const CONTRAST_PAIRS: &[(&str, &str, f32)] = &[
    ("--ss-ink", "--ss-bg", 4.5),
    ("--ss-ink", "--ss-surface", 4.5),
    ("--ss-ink-muted", "--ss-bg", 4.5),
    ("--ss-ink-muted", "--ss-surface", 4.5),
    ("--ss-accent", "--ss-surface", 4.5),
    ("--ss-ok", "--ss-ok-soft", 4.5),
    ("--ss-warn", "--ss-warn-soft", 4.5),
    ("--ss-bad", "--ss-bad-soft", 4.5),
    ("--ss-info", "--ss-info-soft", 4.5),
    ("--ss-accent-ink", "--ss-accent", 4.5),
];

/// One reusable component published by this module.
#[derive(Debug, Clone, Copy)]
pub struct Component {
    /// Component name used in the style guide and in tests.
    pub name: &'static str,
    /// The maud entry point (a path inside this module).
    pub entry: &'static str,
    /// Class names the component owns.
    pub classes: &'static [&'static str],
    /// Why a page must use it instead of local markup.
    pub purpose: &'static str,
}

pub const COMPONENTS: &[Component] = &[
    Component {
        name: "Density-aware table",
        entry: "density_table",
        classes: &["ss-table", "ss-table--compact", "ss-chart-twin"],
        purpose: "Data tables; `compact` is persisted per user and never hides a column.",
    },
    Component {
        name: "Status pill",
        entry: "status_pill",
        classes: &[
            "ss-pill",
            "ss-pill--ok",
            "ss-pill--warn",
            "ss-pill--bad",
            "ss-pill--info",
        ],
        purpose: "Health/shard/node state; the state name is the text, never a colour alone.",
    },
    Component {
        name: "Key/value panel",
        entry: "kv_panel",
        classes: &["ss-kv"],
        purpose: "Settings, aliases, mappings, node facts.",
    },
    Component {
        name: "Tabs",
        entry: "tabs",
        classes: &["ss-tabs", "ss-tab", "ss-tab--active"],
        purpose: "Index detail sections with `role=tablist`, roving focus and arrow keys.",
    },
    Component {
        name: "Drawer",
        entry: "drawer",
        classes: &["ss-drawer"],
        purpose: "Non-modal detail/edit surface; Escape closes and focus returns.",
    },
    Component {
        name: "Dialog",
        entry: "dialog",
        classes: &["ss-dialog"],
        purpose: "Destructive confirmation and the reroute preview.",
    },
    Component {
        name: "Toast",
        entry: "toast_region",
        classes: &["ss-toast", "ss-toast--ok", "ss-toast--bad"],
        purpose: "Action outcome; announced through `aria-live=polite`.",
    },
    Component {
        name: "Form controls",
        entry: "text_field",
        classes: &["ss-field", "ss-input", "ss-select", "ss-check"],
        purpose: "Every control has a visible `<label for>`; no placeholder-only label.",
    },
    Component {
        name: "JSON/code editor",
        entry: "json_editor",
        classes: &["ss-code", "ss-code-status"],
        purpose: "Monospace textarea plus a live parse result; invalid JSON blocks submit.",
    },
    Component {
        name: "Chart primitives",
        entry: "chart_bars",
        classes: &["ss-chart", "ss-chart-twin"],
        purpose: "Server-rendered inline SVG with a table twin for every chart.",
    },
    Component {
        name: "Freshness stamp",
        entry: "freshness",
        classes: &["ss-fresh"],
        purpose: "Last successful refresh time; goes stale on a failed refresh (`FR-OS-1626`).",
    },
    Component {
        name: "UX state surfaces",
        entry: "skeleton",
        classes: &["ss-skeleton", "ss-empty", "ss-error", "ss-unavailable"],
        purpose: "Loading, empty, server error (`error.type`/`reason`) and not-available-in-build.",
    },
];

/// The generated token block for `assets/ui.css`.
pub fn tokens_css() -> String {
    let mut css = String::new();
    css.push_str(":root {\n");
    css.push_str("  color-scheme: light dark;\n");
    for token in TOKENS {
        css.push_str("  ");
        css.push_str(token.name);
        css.push_str(": ");
        css.push_str(token.value);
        css.push_str(";\n");
    }
    css.push_str("}\n");
    css.push_str("@media (prefers-color-scheme: dark) {\n");
    css.push_str("  :root:not([data-theme=\"light\"]) {\n");
    for token in TOKENS.iter().filter(|t| t.dark.is_some()) {
        css.push_str("    ");
        css.push_str(token.name);
        css.push_str(": ");
        css.push_str(token.dark.unwrap_or_default());
        css.push_str(";\n");
    }
    css.push_str("  }\n");
    css.push_str("}\n");
    css.push_str(":root[data-theme=\"dark\"] {\n");
    for token in TOKENS.iter().filter(|t| t.dark.is_some()) {
        css.push_str("  ");
        css.push_str(token.name);
        css.push_str(": ");
        css.push_str(token.dark.unwrap_or_default());
        css.push_str(";\n");
    }
    css.push_str("}\n");
    css
}

/// WCAG 2.2 relative luminance of an opaque `#rrggbb` colour.
pub fn relative_luminance(hex: &str) -> Option<f64> {
    let hex = hex.strip_prefix('#')?;
    if hex.len() != 6 {
        return None;
    }
    let channel = |i: usize| -> Option<f64> {
        let v = u8::from_str_radix(&hex[i..i + 2], 16).ok()? as f64 / 255.0;
        Some(if v <= 0.039_28 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        })
    };
    Some(0.2126 * channel(0)? + 0.7152 * channel(2)? + 0.0722 * channel(4)?)
}

/// WCAG 2.2 contrast ratio between two opaque `#rrggbb` colours.
pub fn contrast_ratio(a: &str, b: &str) -> Option<f64> {
    let (la, lb) = (relative_luminance(a)?, relative_luminance(b)?);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    Some((hi + 0.05) / (lo + 0.05))
}

fn token_value(name: &str, dark: bool) -> Option<&'static str> {
    let token = TOKENS.iter().find(|t| t.name == name)?;
    if dark {
        token.dark.or(Some(token.value))
    } else {
        Some(token.value)
    }
}

/// The published style guide. Deterministic: no clock, no environment, `\n`
/// line endings only.
pub fn style_guide_markdown() -> String {
    let mut out = String::new();
    out.push_str("# UI style guide — `023-opensearch` search console\n\n");
    out.push_str(
        "**Generated**, do not edit. Source: `crates/admin-ui/src/ui_components.rs`\n\
         (`TOKENS`, `COMPONENTS`, `CONTRAST_PAIRS`) and `crates/admin-ui/src/assets/ui.css`.\n\
         Regenerate and gate with:\n\n```text\n\
         cargo run -p spacestorage-admin-ui --bin ui-style-guide -- --check\n\
         cargo run -p spacestorage-admin-ui --bin ui-style-guide -- --write\n\
         ```\n\n",
    );
    out.push_str("## 1. Rules\n\n");
    for rule in [
        "maud server-rendered markup, vanilla JS, one stylesheet (`ui.css`) — no framework, no bundler, no CDN (`FR-OS-1601`).",
        "A page never names a colour, size or radius literally: it uses a token through a component class (`FR-OS-1619`).",
        "Light and dark are token sets; the explicit toggle writes `data-theme` on `<html>` and persists it, `prefers-color-scheme` is the default (`FR-OS-1619`).",
        "Every chart has a table twin in the same region (`FR-OS-1611`, `FR-OS-1617`).",
        "Every page carries a freshness stamp; a failed refresh turns it stale instead of showing old data as live (`FR-OS-1626`).",
        "Polling updates go through the keyed renderer; a whole-view `innerHTML` assignment is forbidden (`FR-OS-1621`).",
        "Focus is always visible (`:focus-visible`), the minimum target is 24 × 24 px, and the layout holds at 360 px and 200 % zoom (`FR-OS-1617`, `FR-OS-1618`).",
    ] {
        out.push_str("- ");
        out.push_str(rule);
        out.push('\n');
    }

    out.push_str("\n## 2. Tokens\n\n");
    for group in [
        "color",
        "space",
        "type",
        "elevation",
        "radius",
        "focus",
        "motion",
        "density",
    ] {
        out.push_str(&format!(
            "### {group}\n\n| Token | Light | Dark | Usage |\n|---|---|---|---|\n"
        ));
        for token in TOKENS.iter().filter(|t| t.group == group) {
            out.push_str(&format!(
                "| `{}` | `{}` | {} | {} |\n",
                token.name,
                token.value,
                token
                    .dark
                    .map(|d| format!("`{d}`"))
                    .unwrap_or_else(|| "—".to_string()),
                token.usage
            ));
        }
        out.push('\n');
    }

    out.push_str("### Measured contrast (WCAG 2.2 AA, ≥ 4.5:1)\n\n");
    out.push_str("| Foreground | Background | Ratio | Minimum |\n|---|---|---|---|\n");
    for (fg, bg, min) in CONTRAST_PAIRS {
        let light = pair_ratio(fg, bg, false);
        let dark = pair_ratio(fg, bg, true);
        out.push_str(&format!(
            "| `{fg}` | `{bg}` | light {} / dark {} | {min} |\n",
            light
                .map(|r| format!("{r:.2}:1"))
                .unwrap_or_else(|| "n/a".into()),
            dark.map(|r| format!("{r:.2}:1"))
                .unwrap_or_else(|| "n/a".into()),
        ));
    }

    out.push_str("\n### Generated CSS block\n\n");
    out.push_str(
        "`assets/ui.css` embeds exactly this block between `BEGIN GENERATED TOKENS` and\n\
         `END GENERATED TOKENS`; a test fails when the two disagree.\n\n```css\n",
    );
    out.push_str(&tokens_css());
    out.push_str("```\n");

    out.push_str("\n## 3. Components\n\n| Component | Entry point | Classes | Purpose |\n|---|---|---|---|\n");
    for component in COMPONENTS {
        let classes = component
            .classes
            .iter()
            .map(|c| format!("`.{c}`"))
            .collect::<Vec<_>>()
            .join(" ");
        out.push_str(&format!(
            "| {} | `ui_components::{}` | {} | {} |\n",
            component.name, component.entry, classes, component.purpose
        ));
    }

    out.push_str("\n## 4. JavaScript budget\n\n");
    out.push_str(&format!(
        "Declared ceiling: **{} KiB** over every asset served by `ui_asset`.\n\
         No asset is downloaded at runtime and there is no CDN origin in the CSP.\n\
         The ceiling covers one `search-ui.js` bundle for all thirteen console pages;\n\
         it was raised when the data-management, workbench, Discover, visualise,\n\
         dashboard, snapshot, security and settings pages shipped their renderers.\n",
        JS_BUDGET_BYTES / 1024
    ));
    out.push_str("\n| Asset | Bytes |\n|---|---|\n");
    for (name, bytes) in shipped_assets() {
        out.push_str(&format!("| `{name}` | {bytes} |\n"));
    }
    out.push_str(&format!(
        "| **total** | **{}** |\n",
        shipped_assets().iter().map(|(_, b)| b).sum::<usize>()
    ));

    out.push_str("\n## 5. States\n\n");
    out.push_str(
        "| State | Component | Behaviour |\n|---|---|---|\n\
         | loading | `skeleton` | fixed-height shimmer, `aria-busy=true`, never a spinner-only view |\n\
         | empty | `empty_state` | names what would appear and which endpoint would produce it |\n\
         | error | `error_surface` | prints the server's `error.type` and `reason` verbatim |\n\
         | unavailable | `unavailable_panel` | a page the capability matrix does not back, or a control the server refuses |\n\
         | stale | `freshness` | the previous timestamp stays visible and marked stale after a failed refresh |\n",
    );
    out
}

fn pair_ratio(fg: &str, bg: &str, dark: bool) -> Option<f64> {
    let fg = token_value(fg, dark)?;
    let bg = token_value(bg, dark)?;
    let fg = if fg.starts_with("var(") {
        token_value(fg.trim_start_matches("var(").trim_end_matches(')'), dark)?
    } else {
        fg
    };
    contrast_ratio(fg, bg)
}

/// Assets this crate serves, so the budget table is generated, not asserted by hand.
pub fn shipped_assets() -> Vec<(&'static str, usize)> {
    vec![
        ("ui.css", include_str!("assets/ui.css").len()),
        ("shell.css", include_str!("assets/shell.css").len()),
        ("console.css", include_str!("assets/console.css").len()),
        ("shell.js", include_str!("assets/shell.js").len()),
        ("keyed.js", include_str!("assets/keyed.js").len()),
        ("search-ui.js", include_str!("assets/search-ui.js").len()),
        ("search-ui.css", include_str!("assets/search-ui.css").len()),
        (
            "cluster-map.js",
            include_str!("assets/cluster-map.js").len(),
        ),
        ("console.js", include_str!("assets/console.js").len()),
    ]
}

// ---------------------------------------------------------------------------
// Components
// ---------------------------------------------------------------------------

/// A panel with a heading and an optional freshness slot.
pub fn panel(id: &str, title: &str, body: Markup) -> Markup {
    html! {
        section class="ss-panel" id=(id) aria-labelledby=(format!("{id}-title")) {
            div class="ss-panel-head" {
                h2 id=(format!("{id}-title")) { (title) }
                p class="ss-fresh" id=(format!("{id}-fresh")) role="status" aria-live="polite" { "not loaded yet" }
            }
            (body)
        }
    }
}

/// Freshness stamp slot (`FR-OS-1626`).
pub fn freshness(slot_id: &str) -> Markup {
    html! { p class="ss-fresh" id=(slot_id) role="status" aria-live="polite" { "not loaded yet" } }
}

/// Health/shard/node state pill. The text is the state; colour is secondary.
pub fn status_pill(state: &str) -> Markup {
    let (class, text) = match state {
        "green" | "ready" | "STARTED" | "open" | "ok" => ("ss-pill--ok", state),
        "yellow" | "warn" | "RELOCATING" | "INITIALIZING" | "pending" => ("ss-pill--warn", state),
        "red" | "failed" | "UNASSIGNED" | "closed" | "error" => ("ss-pill--bad", state),
        other => ("ss-pill--info", other),
    };
    html! { span class={"ss-pill " (class)} { (text) } }
}

/// Key/value panel.
pub fn kv_panel(id: &str, rows: &[(String, String)]) -> Markup {
    html! {
        dl class="ss-kv" id=(id) {
            @for (key, value) in rows {
                dt { (key) }
                dd class="ss-mono" { (value) }
            }
        }
    }
}

/// Accessible tabs. `active` is the id of the panel that is shown.
pub fn tabs(group: &str, items: &[(&str, &str)], active: &str) -> Markup {
    html! {
        div class="ss-tabs" role="tablist" aria-label=(format!("{group} sections")) {
            @for (id, label) in items {
                button type="button" role="tab" class="ss-tab"
                    id=(format!("{group}-tab-{id}"))
                    aria-controls=(format!("{group}-panel-{id}"))
                    aria-selected=(if *id == active { "true" } else { "false" })
                    tabindex=(if *id == active { "0" } else { "-1" }) {
                    (label)
                }
            }
        }
    }
}

/// Non-modal drawer; `hidden` until the page opens it.
pub fn drawer(id: &str, title: &str, body: Markup) -> Markup {
    html! {
        aside class="ss-drawer" id=(id) hidden role="region" aria-labelledby=(format!("{id}-title")) {
            div class="ss-drawer-head" {
                h2 id=(format!("{id}-title")) { (title) }
                button type="button" class="ss-icon-btn" data-ss-close=(id) aria-label="Close panel" { "×" }
            }
            (body)
        }
    }
}

/// Modal dialog for a destructive confirmation or a dry-run preview.
pub fn dialog(id: &str, title: &str, body: Markup) -> Markup {
    html! {
        div class="ss-dialog-backdrop" id=(format!("{id}-backdrop")) hidden {
            div class="ss-dialog" id=(id) role="dialog" aria-modal="true" aria-labelledby=(format!("{id}-title")) {
                h2 id=(format!("{id}-title")) { (title) }
                (body)
            }
        }
    }
}

/// Toast region; pages push into it through `SSKeyed.toast`.
pub fn toast_region() -> Markup {
    html! { div class="ss-toasts" id="ss-toasts" role="status" aria-live="polite" aria-atomic="false" {} }
}

/// Text input with a visible label.
pub fn text_field(id: &str, label: &str, value: &str, hint: Option<&str>) -> Markup {
    html! {
        p class="ss-field" {
            label for=(id) { (label) }
            input class="ss-input" id=(id) type="text" value=(value) autocomplete="off" aria-describedby=(hint.map(|_| format!("{id}-hint")).unwrap_or_default());
            @if let Some(hint) = hint {
                span class="ss-hint" id=(format!("{id}-hint")) { (hint) }
            }
        }
    }
}

/// Select with a visible label.
pub fn select_field(id: &str, label: &str, options: &[(&str, &str)]) -> Markup {
    html! {
        p class="ss-field" {
            label for=(id) { (label) }
            select class="ss-select" id=(id) {
                @for (value, text) in options {
                    option value=(value) { (text) }
                }
            }
        }
    }
}

/// Checkbox with a visible label (also drives the table density switch).
pub fn checkbox_field(id: &str, label: &str, checked: bool) -> Markup {
    html! {
        p class="ss-field ss-field--inline" {
            input class="ss-check" id=(id) type="checkbox" checked[checked];
            label for=(id) { (label) }
        }
    }
}

/// Monospace JSON editor plus a parse-status line the page script updates.
pub fn json_editor(id: &str, label: &str, value: &str) -> Markup {
    html! {
        div class="ss-field" {
            label for=(id) { (label) }
            textarea class="ss-code" id=(id) rows="10" spellcheck="false" aria-describedby=(format!("{id}-status")) { (value) }
            p class="ss-code-status" id=(format!("{id}-status")) role="status" aria-live="polite" { "valid JSON checked on submit" }
        }
    }
}

/// Density-aware table. `rows` are already-escaped cells (plain text).
pub fn density_table(
    id: &str,
    caption: &str,
    columns: &[&str],
    rows: &[Vec<String>],
    compact: bool,
) -> Markup {
    html! {
        table class={"ss-table" (if compact { " ss-table--compact" } else { "" })} id=(id) {
            caption { (caption) }
            thead {
                tr {
                    @for column in columns {
                        th scope="col" { (column) }
                    }
                }
            }
            tbody {
                @for row in rows {
                    tr {
                        @for cell in row {
                            td { (cell) }
                        }
                    }
                }
            }
        }
    }
}

/// Server-rendered bar chart with its table twin (`FR-OS-1611`, `FR-OS-1617`).
pub fn chart_bars(id: &str, caption: &str, series: &[(String, f64)]) -> Markup {
    let max = series.iter().map(|(_, v)| *v).fold(0.0_f64, f64::max);
    let width = 320.0_f64;
    let height = 120.0_f64;
    let n = series.len().max(1) as f64;
    let bar = (width / n).min(48.0);
    html! {
        figure class="ss-chart" id=(id) {
            svg role="img" aria-labelledby=(format!("{id}-caption")) viewBox=(format!("0 0 {width} {height}"))
                width="100%" height="120" preserveAspectRatio="none" {
                title id=(format!("{id}-caption")) { (caption) }
                @for (index, (label, value)) in series.iter().enumerate() {
                    @let h = if max > 0.0 { (value / max) * (height - 8.0) } else { 0.0 };
                    rect class="ss-chart-bar" x=(format!("{:.2}", index as f64 * bar))
                        y=(format!("{:.2}", height - h)) width=(format!("{:.2}", (bar - 4.0).max(1.0)))
                        height=(format!("{:.2}", h)) {
                        title { (label) ": " (value) }
                    }
                }
            }
            figcaption { (caption) }
            table class="ss-table ss-chart-twin" {
                caption { (caption) " (table)" }
                thead { tr { th scope="col" { "Bucket" } th scope="col" { "Value" } } }
                tbody {
                    @for (label, value) in series {
                        tr { td { (label) } td class="ss-mono" { (value) } }
                    }
                }
            }
        }
    }
}

/// Loading skeleton with a fixed row count so the layout does not jump.
pub fn skeleton(id: &str, rows: usize) -> Markup {
    html! {
        div class="ss-skeleton" id=(id) aria-busy="true" aria-live="polite" {
            p class="ss-sr-only" { "Loading" }
            @for _ in 0..rows {
                span class="ss-skeleton-row" aria-hidden="true" {}
            }
        }
    }
}

/// Empty state that names the endpoint which would produce data.
pub fn empty_state(id: &str, message: &str, endpoint: &str) -> Markup {
    html! {
        p class="ss-empty" id=(id) {
            (message) " "
            span class="ss-mono" { (endpoint) }
        }
    }
}

/// Error surface slot; the page script fills it with the server's
/// `error.type`/`reason` verbatim.
pub fn error_surface(id: &str) -> Markup {
    html! { div class="ss-error" id=(id) role="alert" hidden {} }
}

/// "Not available in this build" panel (`T209`), built from the capability map.
pub fn unavailable_panel(id: &str, title: &str, rows: &[(String, String, String)]) -> Markup {
    html! {
        section class="ss-unavailable" id=(id) aria-labelledby=(format!("{id}-title")) {
            h2 id=(format!("{id}-title")) { (title) }
            p { "This build does not serve this page. The reason is the capability matrix, not a temporary failure." }
            table class="ss-table ss-table--compact" {
                caption { "Capability rows this page depends on" }
                thead { tr { th scope="col" { "Row" } th scope="col" { "Capability" } th scope="col" { "Status" } } }
                tbody {
                    @for (row, capability, status) in rows {
                        tr { td class="ss-mono" { (row) } td { (capability) } td { (status) } }
                    }
                }
            }
        }
    }
}

/// A control the server refuses: disabled, and the reason is the server's own.
pub fn disabled_control(id: &str, label: &str, reason: &str) -> Markup {
    html! {
        p class="ss-field ss-field--inline" {
            button type="button" class="ss-btn" id=(id) disabled aria-describedby=(format!("{id}-reason")) { (label) }
            span class="ss-hint" id=(format!("{id}-reason")) { (reason) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_contrast_pair_meets_aa_in_both_themes() {
        for (fg, bg, min) in CONTRAST_PAIRS {
            for dark in [false, true] {
                let ratio = pair_ratio(fg, bg, dark)
                    .unwrap_or_else(|| panic!("{fg} on {bg}: unresolvable token"));
                assert!(
                    ratio >= *min as f64,
                    "{fg} on {bg} (dark={dark}) is {ratio:.2}:1, below {min}:1"
                );
            }
        }
    }

    #[test]
    fn token_names_are_unique_and_prefixed() {
        let mut seen = std::collections::BTreeSet::new();
        for token in TOKENS {
            assert!(
                token.name.starts_with("--ss-"),
                "{} is not namespaced",
                token.name
            );
            assert!(seen.insert(token.name), "{} is declared twice", token.name);
            assert!(!token.usage.is_empty(), "{} has no usage note", token.name);
        }
    }

    #[test]
    fn style_guide_is_deterministic() {
        let first = style_guide_markdown();
        assert_eq!(first, style_guide_markdown());
        assert!(first.contains("## 2. Tokens"));
        for token in TOKENS {
            assert!(first.contains(token.name), "guide omits {}", token.name);
        }
        for component in COMPONENTS {
            assert!(
                first.contains(component.name),
                "guide omits {}",
                component.name
            );
        }
    }

    #[test]
    fn shipped_assets_within_budget() {
        let total: usize = shipped_assets().iter().map(|(_, bytes)| bytes).sum();
        assert!(
            total <= JS_BUDGET_BYTES,
            "assets are {total} bytes, over the {} byte budget",
            JS_BUDGET_BYTES
        );
    }
}
