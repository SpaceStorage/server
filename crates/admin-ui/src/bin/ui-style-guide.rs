//! Generate and verify the published UI style guide (`023` T207, `FR-OS-1602`).
//!
//! Usage:
//!   cargo run -p spacestorage-admin-ui --bin ui-style-guide -- --write
//!   cargo run -p spacestorage-admin-ui --bin ui-style-guide -- --check
//!
//! `--check` exits `0` when both artifacts are current, `4` when they differ.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use spacestorage_admin_ui::ui_components::{tokens_css, TOKENS_BEGIN, TOKENS_END};

const STYLE_GUIDE: &str = "specs/023-opensearch/artifacts/ui-style-guide.md";
const UI_CSS: &str = "crates/admin-ui/src/assets/ui.css";

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("crates/admin-ui has a workspace root")
        .to_path_buf()
}

/// `assets/ui.css` with the generated token block replaced by the Rust source.
fn css_with_tokens(raw: &str) -> String {
    let start = raw
        .find(TOKENS_BEGIN)
        .expect("ui.css carries the generated-token start marker");
    let end = raw
        .find(TOKENS_END)
        .expect("ui.css carries the generated-token end marker");
    assert!(start < end, "ui.css markers are in order");
    let mut out = String::with_capacity(raw.len());
    out.push_str(&raw[..start + TOKENS_BEGIN.len()]);
    out.push('\n');
    out.push_str(&tokens_css());
    out.push_str(&raw[end..]);
    out
}

fn compare(path: &Path, expected: &str) -> bool {
    match fs::read_to_string(path) {
        Ok(actual) => actual == expected,
        Err(_) => false,
    }
}

fn main() -> ExitCode {
    let root = workspace_root();
    let style_guide_path = root.join(STYLE_GUIDE);
    let css_path = root.join(UI_CSS);

    let raw_css = fs::read_to_string(&css_path).expect("read ui.css");
    let expected_css = css_with_tokens(&raw_css);
    let expected_guide = spacestorage_admin_ui::ui_components::style_guide_markdown();

    match std::env::args().nth(1).as_deref() {
        Some("--write") => {
            fs::write(&css_path, &expected_css).expect("write ui.css");
            // The guide's asset table counts the bytes of `ui.css`, so the
            // stylesheet is written first and the guide is rendered after it.
            let guide = spacestorage_admin_ui::ui_components::style_guide_markdown();
            fs::write(&style_guide_path, &guide).expect("write style guide");
            println!("wrote {STYLE_GUIDE} and the token block in {UI_CSS}");
            ExitCode::SUCCESS
        }
        Some("--check") => {
            let guide_ok = compare(&style_guide_path, &expected_guide);
            let css_ok = compare(&css_path, &expected_css);
            if !guide_ok {
                eprintln!("stale: {STYLE_GUIDE}");
            }
            if !css_ok {
                eprintln!("stale: token block in {UI_CSS}");
            }
            if guide_ok && css_ok {
                println!("style guide and token block are current");
                ExitCode::SUCCESS
            } else {
                eprintln!("run: cargo run -p spacestorage-admin-ui --bin ui-style-guide -- --write");
                ExitCode::from(4)
            }
        }
        _ => {
            eprintln!("usage: ui-style-guide --write | --check");
            ExitCode::from(2)
        }
    }
}
