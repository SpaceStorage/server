//! T071 (FR-086; R16; SC-009): emit the three-status WebDAV capability table
//! from `specs/022-webdav-protocol/contracts/capability-matrix.md` plus the
//! Suite A/B results.
//!
//! Outputs `docs/webdav-capability-table.{md,json}` and copies both into
//! `specs/022-webdav-protocol/artifacts/` (T073). The JSON twin carries
//! `suite_a_pass`, `suite_b_rows[]`, and the git tag (SC-009 audit).
//!
//! `rustc scripts/webdav-capability-gen.rs -o target/webdav-capability-gen && ./target/webdav-capability-gen`
//!
//! `suite_a_pass` is true when `tests/webdav-interop/matrix/suite-a.json` records
//! a green run (`harness/run-suite-a.sh`), or when `WEBDAV_SUITE_A_PASS=1` /
//! `--suite-a-pass` is set. `suite_b_executed` is true only when
//! `tests/webdav-interop/matrix/results.json` has no failed row. Supported rows
//! are marked `suite_a`/`suite_b` accordingly; Unsupported-by-design rows carry
//! the probe keyword the Suite A probe exercises; Not-yet-implemented rows are
//! listed with no probe.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const SOURCE: &str = "specs/022-webdav-protocol/contracts/capability-matrix.md";
const MD: &str = "docs/webdav-capability-table.md";
const JSON: &str = "docs/webdav-capability-table.json";
const ARTIFACT_DIR: &str = "specs/022-webdav-protocol/artifacts";

#[derive(Clone)]
struct Row {
    capability: String,
    status: &'static str,
    notes: String,
    probe: Option<&'static str>,
}

fn main() {
    let root = env::args()
        .nth(1)
        .filter(|a| !a.starts_with("--"))
        .map(PathBuf::from)
        .unwrap_or_else(|| env::current_dir().expect("cwd"));
    let suite_a_pass = suite_a_pass(&root);
    let suite_b_rows = parse_suite_b(&root.join("tests/webdav-interop/matrix/results.json"));
    let suite_b_pass = !suite_b_rows.is_empty() && suite_b_rows.iter().all(|(_, p)| *p);
    let tag = git_tag();

    let src = root.join(SOURCE);
    let text = fs::read_to_string(&src).unwrap_or_else(|e| panic!("read {src:?}: {e}"));
    let rows = parse_capability_matrix(&text);
    assert!(
        rows.iter().any(|r| r.status == "supported"),
        "no Supported rows parsed from {SOURCE}"
    );

    let json = render_json(&rows, suite_a_pass, suite_b_pass, &suite_b_rows, &tag);
    let md = render_markdown(&rows, suite_a_pass, suite_b_pass, &suite_b_rows, &tag);

    for (path, body) in [(MD, &md), (JSON, &json)] {
        let full = root.join(path);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).ok();
        }
        fs::write(&full, body).unwrap_or_else(|e| panic!("write {full:?}: {e}"));
    }
    // T073: the release workflow copies the generated table into `artifacts/`.
    let art = root.join(ARTIFACT_DIR);
    fs::create_dir_all(&art).ok();
    fs::write(art.join("webdav-capability-table.md"), &md).unwrap();
    fs::write(art.join("webdav-capability-table.json"), &json).unwrap();

    let n_unsup = rows.iter().filter(|r| r.status == "unsupported_by_design").count();
    let n_nyi = rows.iter().filter(|r| r.status == "not_yet_implemented").count();
    eprintln!(
        "wrote {} rows ({} supported, {} unsupported, {} not-yet-implemented); suite_a_pass={suite_a_pass}, suite_b_pass={suite_b_pass}",
        rows.len(),
        rows.len() - n_unsup - n_nyi,
        n_unsup,
        n_nyi
    );
}

/// Parse the contract's three-status tables into ordered rows.
fn parse_capability_matrix(text: &str) -> Vec<Row> {
    let mut status: Option<&'static str> = None;
    let mut rows = Vec::new();
    for line in text.lines() {
        if line.starts_with("## Supported and tested") {
            status = Some("supported");
        } else if line.starts_with("## Unsupported by design") {
            status = Some("unsupported_by_design");
        } else if line.starts_with("## Not yet implemented") {
            status = Some("not_yet_implemented");
        } else if line.starts_with("## ") {
            status = None;
        }
        let Some(st) = status else { continue };
        if !line.starts_with("| ") || line.contains("---") {
            continue;
        }
        // The contract escapes intra-cell pipes as `\|`; split only on bare
        // `|` (guard the escaped ones behind a placeholder) so `Depth: 0\|1\|
        // infinity` stays one cell instead of leaking a trailing `\`.
        let cells: Vec<String> = line
            .replace("\\|", "\u{1}")
            .trim_matches('|')
            .split('|')
            .map(|c| c.replace('\u{1}', "|").trim().to_string())
            .collect();
        let Some(first) = cells.first() else { continue };
        if first.is_empty()
            || matches!(
                first.as_str(),
                "Method" | "Class" | "Behaviour" | "Capability" | "Status" | "Row"
            )
        {
            continue;
        }
        let notes = cells
            .iter()
            .skip(1)
            .filter(|c| !c.is_empty())
            .cloned()
            .collect::<Vec<_>>()
            .join(" — ");
        let probe = if st == "unsupported_by_design" {
            Some(probe_for(first))
        } else {
            None
        };
        rows.push(Row {
            capability: first.clone(),
            status: st,
            notes,
            probe,
        });
    }
    rows
}

/// The Suite A probe keyword that exercises an Unsupported-by-design row.
fn probe_for(capability: &str) -> &'static str {
    let c = capability.to_ascii_lowercase();
    if c.contains("acl") || c.contains("access-control") {
        "ACL"
    } else if c.contains("versioning") || c.contains("deltav") {
        "VERSIONING"
    } else if c.contains("search") {
        "SEARCH"
    } else if c.contains("caldav") || c.contains("carddav") {
        "CALDAV"
    } else if c.contains("bind") {
        "BIND"
    } else if c.contains("class 3") {
        "CLASS3"
    } else if c.contains("distributed-lock") {
        "DISTRIBUTED_LOCK"
    } else if c.contains("websocket") || c.contains("non-http") {
        "WEBSOCKET"
    } else {
        "UNKNOWN"
    }
}

fn suite_a_pass(root: &Path) -> bool {
    if env::args().any(|a| a == "--suite-a-pass")
        || matches!(env::var("WEBDAV_SUITE_A_PASS").as_deref(), Ok("1") | Ok("true"))
    {
        return true;
    }
    let path = root.join("tests/webdav-interop/matrix/suite-a.json");
    match fs::read_to_string(path) {
        Ok(t) => t.replace(' ', "").contains("\"pass\":true"),
        Err(_) => false,
    }
}

/// Parse the harness `matrix/results.json` row ids + pass flags (no serde).
fn parse_suite_b(path: &Path) -> Vec<(String, bool)> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if !line.starts_with('{') || !line.contains("\"id\":") {
            continue;
        }
        let Some(id) = extract_string(line, "\"id\":") else {
            continue;
        };
        let pass = line.contains("\"pass\":true");
        rows.push((id, pass));
    }
    rows
}

fn extract_string(line: &str, key: &str) -> Option<String> {
    let rest = line.split(key).nth(1)?;
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn git_tag() -> String {
    if let Ok(tag) = env::var("WEBDAV_TAG") {
        if !tag.is_empty() {
            return tag;
        }
    }
    for args in [["describe", "--tags", "--always"], ["rev-parse", "--short", "HEAD"]] {
        if let Ok(out) = Command::new("git").args(args).output() {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !s.is_empty() {
                    return s;
                }
            }
        }
    }
    "unknown".into()
}

fn render_json(
    rows: &[Row],
    suite_a_pass: bool,
    suite_b_pass: bool,
    suite_b_rows: &[(String, bool)],
    tag: &str,
) -> String {
    let mut s = String::from("{\n");
    s.push_str(&format!("  \"source\": \"{SOURCE}\",\n"));
    s.push_str(&format!("  \"tag\": \"{}\",\n", escape(tag)));
    s.push_str(&format!("  \"suite_a_pass\": {suite_a_pass},\n"));
    s.push_str(&format!("  \"suite_b_executed\": {suite_b_pass},\n"));
    s.push_str("  \"suite_b_rows\": [");
    for (i, (id, pass)) in suite_b_rows.iter().enumerate() {
        if i > 0 {
            s.push_str(", ");
        }
        s.push_str(&format!("{{\"id\": \"{}\", \"pass\": {pass}}}", escape(id)));
    }
    s.push_str("],\n  \"rows\": [\n");
    for (i, r) in rows.iter().enumerate() {
        if i > 0 {
            s.push_str(",\n");
        }
        let supported = r.status == "supported";
        let probe = match r.probe {
            Some(p) => format!("\"{p}\""),
            None => "null".into(),
        };
        s.push_str(&format!(
            "    {{\"capability\": \"{}\", \"status\": \"{}\", \"notes\": \"{}\", \"suite_a\": {}, \"suite_b\": {}, \"probe\": {}}}",
            escape(&r.capability),
            r.status,
            escape(&r.notes),
            supported && suite_a_pass,
            supported && suite_b_pass,
            probe,
        ));
    }
    s.push_str("\n  ]\n}\n");
    s
}

fn render_markdown(
    rows: &[Row],
    suite_a_pass: bool,
    suite_b_pass: bool,
    suite_b_rows: &[(String, bool)],
    tag: &str,
) -> String {
    let mut md = String::from("# WebDAV capability property table\n\n");
    md.push_str(&format!(
        "Generated from `{SOURCE}` by `scripts/webdav-capability-gen.rs`.\n\n"
    ));
    md.push_str(&format!("- Tag: `{tag}`\n"));
    md.push_str(&format!("- Suite A (protocol conformance) green: `{suite_a_pass}`\n"));
    md.push_str(&format!(
        "- Suite B (headless interop) all rows passed: `{suite_b_pass}`\n"
    ));
    if !suite_b_rows.is_empty() {
        let summary: Vec<String> = suite_b_rows
            .iter()
            .map(|(id, p)| format!("{id}={}", if *p { "pass" } else { "fail" }))
            .collect();
        md.push_str(&format!("- Suite B rows: {}\n", summary.join(", ")));
    }
    md.push_str(
        "\nSuite A marks are true for Supported rows when this file is regenerated \
         after a green `dialect_webdav_*` run. Suite B is true only when every \
         `tests/webdav-interop/matrix/results.json` row passed.\n\n",
    );
    md.push_str("| Capability | Status | Suite A | Suite B | Notes |\n|---|---|---|---|---|\n");
    for r in rows {
        let supported = r.status == "supported";
        let probe = r.probe.map(|p| format!(" (probe: {p})")).unwrap_or_default();
        let notes = format!("{}{}", r.notes, probe);
        md.push_str(&format!(
            "| {} | {} | {} | {} | {} |\n",
            md_cell(&r.capability),
            r.status,
            supported && suite_a_pass,
            supported && suite_b_pass,
            md_cell(&notes),
        ));
    }
    md
}

/// Escape `|` and newlines so a capability/note never breaks the table.
fn md_cell(s: &str) -> String {
    s.replace('|', "\\|").replace(['\n', '\r'], " ")
}

fn escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}
