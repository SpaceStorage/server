//! Published style guide and generated token block (`023` T207, `FR-OS-1602`).

use spacestorage_admin_ui::ui_components::{
    contrast_ratio, shipped_assets, style_guide_markdown, tokens_css, TOKENS, TOKENS_BEGIN,
    TOKENS_END,
};

const STYLE_GUIDE: &str = include_str!("../../../specs/023-opensearch/artifacts/ui-style-guide.md");
const UI_CSS: &str = include_str!("../src/assets/ui.css");

/// The block `ui.css` embeds, including both markers.
fn css_block() -> &'static str {
    let start = UI_CSS.find(TOKENS_BEGIN).expect("start marker");
    let end = UI_CSS.find(TOKENS_END).expect("end marker");
    &UI_CSS[start..end + TOKENS_END.len()]
}

#[test]
fn published_style_guide_is_current() {
    assert_eq!(
        style_guide_markdown(),
        STYLE_GUIDE,
        "run: cargo run -p spacestorage-admin-ui --bin ui-style-guide -- --write"
    );
}

#[test]
fn token_block_in_ui_css_matches_the_rust_source() {
    let expected = format!("{TOKENS_BEGIN}\n{}", tokens_css());
    let actual = css_block();
    assert!(
        actual.starts_with(&expected),
        "ui.css token block is stale; regenerate it with ui-style-guide --write"
    );
    assert!(
        actual.ends_with(TOKENS_END),
        "token block must close with {TOKENS_END}"
    );
}

#[test]
fn every_documented_contrast_pair_meets_wcag_aa() {
    for (fg, bg, minimum) in spacestorage_admin_ui::ui_components::CONTRAST_PAIRS {
        let token = |name: &str| {
            TOKENS
                .iter()
                .find(|t| t.name == name)
                .unwrap_or_else(|| panic!("unknown token {name}"))
        };
        let fg_token = token(fg);
        let bg_token = token(bg);
        for (label, fg_value, bg_value) in [
            ("light", fg_token.value, bg_token.value),
            (
                "dark",
                fg_token.dark.unwrap_or(fg_token.value),
                bg_token.dark.unwrap_or(bg_token.value),
            ),
        ] {
            let ratio = contrast_ratio(fg_value, bg_value)
                .unwrap_or_else(|| panic!("{fg} on {bg} is not an opaque hex pair"));
            assert!(
                ratio >= f64::from(*minimum),
                "{label}: {fg} on {bg} is {ratio:.2}:1, below {minimum}:1"
            );
        }
    }
}

#[test]
fn assets_stay_inside_the_declared_budget() {
    let total: usize = shipped_assets().iter().map(|(_, bytes)| bytes).sum();
    assert!(
        total <= spacestorage_admin_ui::ui_components::JS_BUDGET_BYTES,
        "shipped assets are {total} bytes"
    );
    for (name, bytes) in shipped_assets() {
        assert!(bytes > 0, "{name} is empty");
    }
}

#[test]
fn style_guide_names_the_generator() {
    assert!(STYLE_GUIDE.contains("ui-style-guide -- --write"));
    assert!(STYLE_GUIDE.contains("ui-style-guide -- --check"));
}
