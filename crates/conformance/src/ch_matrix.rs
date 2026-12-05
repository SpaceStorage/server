//! Feature-matrix validation (`025` T039; FR-CH-271 / SC-CH-012).
//!
//! The tracker is a machine-checkable artifact: every row has a unique id, a
//! documented family and wave, one of nine statuses, a non-empty reference, and
//! `COMPLETE` only with an evidence link. The rendered `.md` must agree with the
//! JSON on id, family, wave and status. This module is shared by the
//! `ch-matrix` bin and the `ch_w0_matrix` conformance test so both validate the
//! same file with the same rules.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// The nine-rung vocabulary from `contracts/feature-matrix.md`.
pub const STATUS_VOCABULARY: [&str; 9] = [
    "NOT INVESTIGATED",
    "INVESTIGATED",
    "DESIGNED",
    "IMPLEMENTED",
    "UNIT TESTED",
    "INTEGRATION TESTED",
    "FAULT TESTED",
    "COMPATIBILITY VERIFIED",
    "COMPLETE",
];

/// Waves the matrix may assign.
pub const WAVES: [&str; 8] = ["W0", "W1", "W2", "W3", "W4", "W5", "W6", "W7"];

/// Minimum and maximum accepted row counts (the plan's 250–400 envelope).
pub const MIN_ROWS: usize = 250;
pub const MAX_ROWS: usize = 400;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatrixRow {
    pub id: String,
    pub family: String,
    pub feature: String,
    pub reference: String,
    pub product_mapping: String,
    pub wave: String,
    pub status: String,
    pub notes: String,
}

#[derive(Debug, Clone, Default)]
pub struct Report {
    pub rows: usize,
    pub families: BTreeMap<String, usize>,
    pub waves: BTreeMap<String, usize>,
}

/// Repository paths for the JSON source and its rendered Markdown.
pub fn matrix_paths() -> (PathBuf, PathBuf) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../specs/025-clickhouse-analytics/artifacts");
    (root.join("feature-matrix.json"), root.join("feature-matrix.md"))
}

/// Read and validate the checked-in matrix.
pub fn check_repo() -> Result<Report, Vec<String>> {
    let (json, md) = matrix_paths();
    check_files(&json, &md)
}

/// Read and validate a specific pair of files.
pub fn check_files(json_path: &Path, md_path: &Path) -> Result<Report, Vec<String>> {
    let json = std::fs::read_to_string(json_path)
        .map_err(|error| vec![format!("{}: {error}", json_path.display())])?;
    let md = std::fs::read_to_string(md_path)
        .map_err(|error| vec![format!("{}: {error}", md_path.display())])?;
    validate(&json, &md)
}

fn json_string(object: &serde_json::Map<String, serde_json::Value>, key: &str) -> Result<String, String> {
    object
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("row is missing string field '{key}'"))
}

/// Read the matrix's documented family set and rows.
fn parse_json_rows(
    json: &str,
) -> Result<(Vec<serde_json::Map<String, serde_json::Value>>, BTreeSet<String>), String> {
    let value: serde_json::Value =
        serde_json::from_str(json).map_err(|error| format!("matrix JSON: {error}"))?;
    let families = value
        .get("families")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| "matrix JSON has no 'families' object".to_string())?
        .keys()
        .cloned()
        .collect();
    let rows = value
        .get("rows")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "matrix JSON has no 'rows' array".to_string())?
        .iter()
        .map(|row| {
            row.as_object()
                .cloned()
                .ok_or_else(|| "a matrix row is not an object".to_string())
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok((rows, families))
}

fn parse_markdown_rows(md: &str) -> Result<Vec<MatrixRow>, String> {
    let mut rows = Vec::new();
    for line in md.lines() {
        let line = line.trim();
        if !line.starts_with("| CH-") {
            continue;
        }
        let cells: Vec<&str> = line.split('|').map(str::trim).collect();
        // `| id | family | feature | reference | mapping | wave | status | notes |`
        if cells.len() < 9 {
            return Err(format!(
                "markdown row has {} cells, expected 8: {line}",
                cells.len() - 2
            ));
        }
        rows.push(MatrixRow {
            id: cells[1].to_string(),
            family: cells[2].to_string(),
            feature: cells[3].to_string(),
            reference: cells[4].to_string(),
            product_mapping: cells[5].to_string(),
            wave: cells[6].to_string(),
            status: cells[7].to_string(),
            notes: cells[8].to_string(),
        });
    }
    Ok(rows)
}

/// Validate the JSON and its rendered Markdown. Returns every problem found.
pub fn validate(json: &str, md: &str) -> Result<Report, Vec<String>> {
    let mut errors = Vec::new();
    let (objects, documented_families) = match parse_json_rows(json) {
        Ok(parsed) => parsed,
        Err(error) => return Err(vec![error]),
    };

    let mut rows = Vec::new();
    for object in &objects {
        let row = MatrixRow {
            id: json_string(object, "id").unwrap_or_default(),
            family: json_string(object, "family").unwrap_or_default(),
            feature: json_string(object, "feature").unwrap_or_default(),
            reference: json_string(object, "reference").unwrap_or_default(),
            product_mapping: json_string(object, "product_mapping").unwrap_or_default(),
            wave: json_string(object, "wave").unwrap_or_default(),
            status: json_string(object, "status").unwrap_or_default(),
            notes: json_string(object, "notes").unwrap_or_default(),
        };
        if row.id.is_empty() {
            errors.push(format!("a row is missing its id: {row:?}"));
            continue;
        }
        if row.family.is_empty() || !documented_families.contains(&row.family) {
            errors.push(format!("{}: family '{}' is not documented", row.id, row.family));
        }
        if !WAVES.contains(&row.wave.as_str()) {
            errors.push(format!("{}: wave '{}' is not W0..W7", row.id, row.wave));
        }
        if !STATUS_VOCABULARY.contains(&row.status.as_str()) {
            errors.push(format!(
                "{}: status '{}' is not in the nine-rung vocabulary",
                row.id, row.status
            ));
        }
        if row.reference.trim().is_empty() {
            errors.push(format!("{}: reference is empty", row.id));
        }
        if row.status == "COMPLETE"
            && !(row.notes.contains("http://")
                || row.notes.contains("https://")
                || row.product_mapping.contains("http://")
                || row.product_mapping.contains("https://"))
        {
            errors.push(format!("{}: COMPLETE requires an evidence link", row.id));
        }
        rows.push(row);
    }

    if !(MIN_ROWS..=MAX_ROWS).contains(&rows.len()) {
        errors.push(format!(
            "matrix has {} rows, expected {MIN_ROWS}..={MAX_ROWS}",
            rows.len()
        ));
    }

    let mut seen = BTreeSet::new();
    for row in &rows {
        if !seen.insert(row.id.clone()) {
            errors.push(format!("duplicate id {}", row.id));
        }
    }

    let mut families = BTreeMap::new();
    let mut waves = BTreeMap::new();
    for row in &rows {
        *families.entry(row.family.clone()).or_insert(0) += 1;
        *waves.entry(row.wave.clone()).or_insert(0) += 1;
    }
    for family in &documented_families {
        let declared = families.get(family).copied().unwrap_or(0);
        if declared == 0 {
            errors.push(format!("documented family '{family}' has no rows"));
        }
    }

    let markdown = match parse_markdown_rows(md) {
        Ok(rows) => rows,
        Err(error) => {
            errors.push(error);
            Vec::new()
        }
    };
    if markdown.len() != rows.len() {
        errors.push(format!(
            "md/json drift: {} markdown rows vs {} json rows",
            markdown.len(),
            rows.len()
        ));
    }
    let markdown_by_id: BTreeMap<&str, &MatrixRow> =
        markdown.iter().map(|row| (row.id.as_str(), row)).collect();
    for row in &rows {
        let Some(other) = markdown_by_id.get(row.id.as_str()) else {
            errors.push(format!("{}: present in JSON but missing from Markdown", row.id));
            continue;
        };
        if other.family != row.family
            || other.feature != row.feature.replace('|', "\\|")
            || other.wave != row.wave
            || other.status != row.status
        {
            errors.push(format!("{}: md/json field drift", row.id));
        }
    }
    for row in &markdown {
        if !seen.contains(&row.id) {
            errors.push(format!("{}: present in Markdown but missing from JSON", row.id));
        }
    }

    if errors.is_empty() {
        Ok(Report {
            rows: rows.len(),
            families,
            waves,
        })
    } else {
        Err(errors)
    }
}

/// Human-readable summary for the bin's success path.
pub fn summary(report: &Report) -> String {
    let mut out = format!("feature-matrix: {} rows\n", report.rows);
    let waves: Vec<String> = report
        .waves
        .iter()
        .map(|(wave, count)| format!("{wave}={count}"))
        .collect();
    out.push_str(&format!("waves: {}\n", waves.join(" ")));
    let families: Vec<String> = report
        .families
        .iter()
        .map(|(family, count)| format!("{family}={count}"))
        .collect();
    out.push_str(&format!("families: {}\n", families.join(" ")));
    out
}
