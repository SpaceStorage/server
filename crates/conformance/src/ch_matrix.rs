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

/// The four compatibility classes `FR-CH-279` requires for every row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CompatibilityClass {
    Implemented,
    PartialWithDeviation,
    Unsupported,
    NotApplicable,
}

impl CompatibilityClass {
    /// Every class, in the order the report renders them.
    pub const ALL: [Self; 4] = [
        Self::Implemented,
        Self::PartialWithDeviation,
        Self::Unsupported,
        Self::NotApplicable,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Implemented => "implemented",
            Self::PartialWithDeviation => "partial-with-deviation",
            Self::Unsupported => "unsupported",
            Self::NotApplicable => "not-applicable",
        }
    }

    /// Position in [`Self::ALL`], used as the count-array index.
    pub fn index(self) -> usize {
        match self {
            Self::Implemented => 0,
            Self::PartialWithDeviation => 1,
            Self::Unsupported => 2,
            Self::NotApplicable => 3,
        }
    }

    /// The matrix status rungs this class may be assigned from.
    pub fn allowed_statuses(self) -> &'static [&'static str] {
        match self {
            Self::Implemented => &[
                "INTEGRATION TESTED",
                "FAULT TESTED",
                "COMPATIBILITY VERIFIED",
                "COMPLETE",
            ],
            Self::PartialWithDeviation => &[
                "INVESTIGATED",
                "DESIGNED",
                "IMPLEMENTED",
                "UNIT TESTED",
            ],
            Self::Unsupported => &["NOT INVESTIGATED"],
            Self::NotApplicable => &["NOT INVESTIGATED", "INVESTIGATED"],
        }
    }
}

/// Notes phrases that mark a surface `015` excludes on purpose (escape hatches,
/// external connectors, third-party coordination, database engines). Such a row
/// is `not-applicable`: the product will not implement it, so it is not a gap.
/// Every marker is documented in the report with the rows that use it, and the
/// gate fails if a marker reaches an `implemented` row.
pub const EXCLUSION_MARKERS: [&str; 5] = [
    "Security escape",
    "Use product S3 protocol instead",
    "No external connectors",
    "Product catalog replaces database engines",
    "Enforced in review",
];

/// One row plus the class and the detail the report renders for it.
#[derive(Debug, Clone)]
pub struct ClassifiedRow {
    pub row: MatrixRow,
    pub class: CompatibilityClass,
    /// Implemented: the evidence note. Otherwise: the named deviation, reason or
    /// exclusion. Never empty.
    pub detail: String,
}

/// Every row classified as one of the four `FR-CH-279` classes.
#[derive(Debug, Clone, Default)]
pub struct CompatibilityReport {
    pub rows: Vec<ClassifiedRow>,
    /// Counts indexed by [`CompatibilityClass::index`].
    pub counts: [usize; 4],
    pub families: BTreeMap<String, [usize; 4]>,
    pub waves: BTreeMap<String, [usize; 4]>,
}

/// A `015` ceiling statement and the matrix rows that answer it.
#[derive(Debug, Clone, Copy)]
pub struct CeilingArea {
    pub statement: &'static str,
    /// Families whose rows all answer this area (MUST areas).
    pub families: &'static [&'static str],
    /// Explicit row ids (MUST NOT areas need exact rows).
    pub rows: &'static [&'static str],
}

/// The `015` ClickHouse MUST areas this matrix answers.
pub const CEILING_MUST: [CeilingArea; 6] = [
    CeilingArea {
        statement: "Full documented ClickHouse SQL surface (DDL, INSERT, SELECT with \
                    WHERE/GROUP BY/HAVING/ORDER BY/LIMIT/DISTINCT, joins, windows)",
        families: &["SQL"],
        rows: &[],
    },
    CeilingArea {
        statement: "The documented type/function/format set",
        families: &["TYPES", "FUNCS", "FORMATS"],
        rows: &[],
    },
    CeilingArea {
        statement: "Product-native dictionaries",
        families: &["DICTS"],
        rows: &[],
    },
    CeilingArea {
        statement: "Product-native materialized views",
        families: &["VIEWS"],
        rows: &[],
    },
    CeilingArea {
        statement: "ClickHouse native Hello/query/data and the HTTP interface",
        families: &["PROTO"],
        rows: &[],
    },
    CeilingArea {
        statement: "One execution IR behind every ClickHouse surface",
        families: &["EXEC"],
        rows: &[],
    },
];

/// The `015` ClickHouse MUST NOT areas: each surface is refused by name with
/// `48 NOT_IMPLEMENTED` (or simply does not exist), never silently supported.
pub const CEILING_MUST_NOT: [CeilingArea; 3] = [
    CeilingArea {
        statement: "ClickHouse-native replication/Keeper/ZooKeeper",
        families: &[],
        rows: &["CH-REPL-017", "CH-REPL-018"],
    },
    CeilingArea {
        statement: "A second storage-engine product",
        families: &[],
        rows: &["CH-ENGINES-026"],
    },
    CeilingArea {
        statement: "File/URL/HDFS/S3/external-connector escape hatches",
        families: &[],
        rows: &[
            "CH-ENGINES-020",
            "CH-ENGINES-021",
            "CH-ENGINES-022",
            "CH-ENGINES-023",
            "CH-ENGINES-024",
            "CH-SEC-015",
            "CH-DICTS-003",
        ],
    },
];

/// One ceiling area graded against the classified rows.
#[derive(Debug, Clone)]
pub struct AreaVerdict {
    pub statement: &'static str,
    pub rows: usize,
    pub counts: [usize; 4],
    /// Row ids in the area, for the report table.
    pub ids: Vec<String>,
}

impl AreaVerdict {
    /// A MUST area with no implemented row is recorded ceiling debt.
    pub fn is_debt(&self) -> bool {
        self.counts[CompatibilityClass::Implemented.index()] == 0
    }
}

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

/// The checked-in JSON source of the matrix.
pub fn matrix_json_path() -> PathBuf {
    matrix_paths().0
}

/// The checked-in compatibility report rendered from [`matrix_json_path`].
pub fn compatibility_report_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../specs/025-clickhouse-analytics/artifacts/compatibility-report.md")
}

/// Parse the matrix JSON into rows without validating the rendered Markdown.
pub fn rows_from_json(json: &str) -> Result<Vec<MatrixRow>, String> {
    let (objects, _) = parse_json_rows(json)?;
    Ok(objects
        .iter()
        .map(|object| MatrixRow {
            id: json_string(object, "id").unwrap_or_default(),
            family: json_string(object, "family").unwrap_or_default(),
            feature: json_string(object, "feature").unwrap_or_default(),
            reference: json_string(object, "reference").unwrap_or_default(),
            product_mapping: json_string(object, "product_mapping").unwrap_or_default(),
            wave: json_string(object, "wave").unwrap_or_default(),
            status: json_string(object, "status").unwrap_or_default(),
            notes: json_string(object, "notes").unwrap_or_default(),
        })
        .collect())
}

/// The exclusion marker a row's notes carry, if any.
pub fn exclusion_marker(row: &MatrixRow) -> Option<&'static str> {
    let notes = row.notes.to_ascii_lowercase();
    EXCLUSION_MARKERS
        .iter()
        .copied()
        .find(|marker| notes.contains(&marker.to_ascii_lowercase()))
}

/// Classify one row. The class is a function of the row alone (`FR-CH-279`).
pub fn classify(row: &MatrixRow) -> CompatibilityClass {
    if exclusion_marker(row).is_some() {
        return CompatibilityClass::NotApplicable;
    }
    match STATUS_VOCABULARY
        .iter()
        .position(|status| *status == row.status)
    {
        Some(rank) if rank >= 5 => CompatibilityClass::Implemented,
        // DESIGNED / IMPLEMENTED / UNIT TESTED are also partial: the row claims
        // less than an integration-tested surface.
        Some(_) if row.status != "NOT INVESTIGATED" => CompatibilityClass::PartialWithDeviation,
        _ => CompatibilityClass::Unsupported,
    }
}

/// The detail the report renders in the row's class section. Never empty.
pub fn detail(row: &MatrixRow, class: CompatibilityClass) -> String {
    let notes = row.notes.trim();
    if !notes.is_empty() {
        return notes.to_string();
    }
    match class {
        CompatibilityClass::Implemented => "no evidence note recorded".to_string(),
        CompatibilityClass::PartialWithDeviation => {
            "the row names no remaining gap beyond its status rung".to_string()
        }
        CompatibilityClass::Unsupported => {
            "not investigated; the matrix records no evidence".to_string()
        }
        CompatibilityClass::NotApplicable => {
            "excluded by the compatibility ceiling; the notes record no marker".to_string()
        }
    }
}

/// Classify every row, sorting by id so the report cannot depend on input order.
pub fn report_from_rows(rows: &[MatrixRow]) -> CompatibilityReport {
    let mut rows: Vec<MatrixRow> = rows.to_vec();
    rows.sort_by(|left, right| left.id.cmp(&right.id));
    let mut report = CompatibilityReport::default();
    for row in rows {
        let class = classify(&row);
        let index = class.index();
        report.counts[index] += 1;
        report.families.entry(row.family.clone()).or_insert([0; 4])[index] += 1;
        report.waves.entry(row.wave.clone()).or_insert([0; 4])[index] += 1;
        let detail = detail(&row, class);
        report.rows.push(ClassifiedRow { row, class, detail });
    }
    report
}

/// Read the checked-in matrix and classify it.
pub fn compatibility_report() -> Result<CompatibilityReport, Vec<String>> {
    let path = matrix_json_path();
    let json = std::fs::read_to_string(&path)
        .map_err(|error| vec![format!("{}: {error}", path.display())])?;
    let rows = rows_from_json(&json).map_err(|error| vec![error])?;
    if rows.is_empty() {
        return Err(vec!["matrix JSON has no rows".to_string()]);
    }
    let report = report_from_rows(&rows);
    let problems = validate_compatibility(&report);
    if problems.is_empty() {
        Ok(report)
    } else {
        Err(problems)
    }
}

/// Grade a ceiling area against the classified rows.
pub fn grade_area(report: &CompatibilityReport, area: &CeilingArea) -> AreaVerdict {
    let mut counts = [0usize; 4];
    let mut ids = Vec::new();
    for classified in &report.rows {
        let in_family = area.families.contains(&classified.row.family.as_str());
        let in_rows = area.rows.contains(&classified.row.id.as_str());
        if !in_family && !in_rows {
            continue;
        }
        counts[classified.class.index()] += 1;
        ids.push(classified.row.id.clone());
    }
    AreaVerdict {
        statement: area.statement,
        rows: ids.len(),
        counts,
        ids,
    }
}

/// Grade both ceiling lists against the classified rows.
pub fn ceiling_verdicts(report: &CompatibilityReport) -> (Vec<AreaVerdict>, Vec<AreaVerdict>) {
    let must = CEILING_MUST
        .iter()
        .map(|area| grade_area(report, area))
        .collect();
    let must_not = CEILING_MUST_NOT
        .iter()
        .map(|area| grade_area(report, area))
        .collect();
    (must, must_not)
}

/// Structural problems the report must never contain.
pub fn validate_compatibility(report: &CompatibilityReport) -> Vec<String> {
    let mut errors = Vec::new();
    let mut seen = BTreeSet::new();
    for classified in &report.rows {
        let row = &classified.row;
        if !seen.insert(row.id.clone()) {
            errors.push(format!("{}: classified twice", row.id));
        }
        if !CompatibilityClass::ALL.contains(&classified.class) {
            errors.push(format!("{}: class is not one of the four", row.id));
        }
        if !classified
            .class
            .allowed_statuses()
            .contains(&row.status.as_str())
        {
            errors.push(format!(
                "{}: class '{}' is inconsistent with status '{}'",
                row.id,
                classified.class.as_str(),
                row.status
            ));
        }
        if classify(row) != classified.class {
            errors.push(format!("{}: class is not a function of the row", row.id));
        }
        if classified.detail.trim().is_empty() {
            errors.push(format!("{}: the class names nothing", row.id));
        }
    }
    let total: usize = report.counts.iter().sum();
    if total != report.rows.len() {
        errors.push(format!(
            "class counts sum to {total} but the report has {} rows",
            report.rows.len()
        ));
    }
    if !(MIN_ROWS..=MAX_ROWS).contains(&report.rows.len()) {
        errors.push(format!(
            "report has {} rows, expected {MIN_ROWS}..={MAX_ROWS}",
            report.rows.len()
        ));
    }
    let (must, must_not) = ceiling_verdicts(report);
    for verdict in &must_not {
        if verdict.rows == 0 {
            errors.push(format!("MUST NOT area has no matrix row: {}", verdict.statement));
        }
        if verdict.counts[CompatibilityClass::Implemented.index()] != 0 {
            errors.push(format!(
                "MUST NOT area is classified implemented: {}",
                verdict.statement
            ));
        }
    }
    for verdict in &must {
        if verdict.rows == 0 {
            errors.push(format!("MUST area has no matrix row: {}", verdict.statement));
        }
    }
    errors
}

/// The ceiling row ids a report claims, in report order.
fn area_label(verdict: &AreaVerdict) -> String {
    verdict.ids.join(", ")
}

fn cell(text: &str) -> String {
    let cleaned = text.replace('\n', " ").replace('|', "\\|");
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "—".to_string()
    } else {
        trimmed.to_string()
    }
}

fn class_counts(counts: &[usize; 4]) -> String {
    CompatibilityClass::ALL
        .iter()
        .map(|class| counts[class.index()].to_string())
        .collect::<Vec<_>>()
        .join(" | ")
}

/// Render the report. Byte-identical for the same matrix rows in any order.
pub fn render(report: &CompatibilityReport) -> String {
    let (must, must_not) = ceiling_verdicts(report);
    let mut out = String::new();
    out.push_str("# ClickHouse Compatibility Report\n\n");
    out.push_str("**Feature**: `specs/025-clickhouse-analytics` — T215 (`FR-CH-272`, `FR-CH-276`, `FR-CH-279`, `SC-CH-012`)  \n");
    out.push_str(&format!(
        "**Source**: [`feature-matrix.json`](feature-matrix.json), {} rows, each classified exactly once  \n",
        report.rows.len()
    ));
    out.push_str(
        "**Generated**: `spacestorage_conformance::ch_matrix::render`; checked byte-for-byte by `crates/conformance/tests/ch_complete_matrix.rs`, so this file cannot drift from the matrix  \n",
    );
    out.push_str("**Ceiling**: `.specify/intent/15-compatibility-and-limits.md`, ClickHouse row\n\n");

    let debt: Vec<&AreaVerdict> = must.iter().filter(|verdict| verdict.is_debt()).collect();
    out.push_str(&format!(
        "Every row is one of four classes: **{} implemented**, **{} partial-with-deviation**, \
         **{} unsupported**, **{} not-applicable**. {}/{} ceiling MUST areas have no implemented row \
         (recorded as debt in §8, not hidden).\n\n",
        report.counts[0],
        report.counts[1],
        report.counts[2],
        report.counts[3],
        debt.len(),
        must.len()
    ));

    out.push_str("## 1. Classification rule\n\n");
    out.push_str("The class is a function of the row's status and notes alone; no hand-written per-row verdict exists.\n\n");
    out.push_str("| Status rung | Class | Meaning |\n| --- | --- | --- |\n");
    out.push_str("| `NOT INVESTIGATED` | `unsupported` | the product does not implement the surface |\n");
    out.push_str("| `INVESTIGATED` | `partial-with-deviation` | part of the surface ships (a subset or a named refusal) and the remaining gap is named |\n");
    out.push_str("| `DESIGNED` / `IMPLEMENTED` / `UNIT TESTED` | `partial-with-deviation` | less than an integration-tested surface |\n");
    out.push_str("| `INTEGRATION TESTED` or higher | `implemented` | a wave gate proves the surface |\n");
    out.push_str("| any rung whose notes carry an exclusion marker | `not-applicable` | `015` excludes the surface, so it is not a gap |\n\n");
    out.push_str("Exclusion markers (documented, not inferred per row):\n\n");
    for marker in EXCLUSION_MARKERS {
        let ids: Vec<String> = report
            .rows
            .iter()
            .filter(|classified| exclusion_marker(&classified.row) == Some(marker))
            .map(|classified| classified.row.id.clone())
            .collect();
        out.push_str(&format!("- `{marker}` — {}\n", ids.join(", ")));
    }
    out.push('\n');

    out.push_str("## 2. Summary\n\n");
    out.push_str("### 2.1 By wave\n\n");
    out.push_str("| Wave | implemented | partial-with-deviation | unsupported | not-applicable | rows |\n| --- | --- | --- | --- | --- | --- |\n");
    for wave in WAVES {
        let counts = report.waves.get(wave).copied().unwrap_or([0; 4]);
        let total: usize = counts.iter().sum();
        out.push_str(&format!("| {wave} | {} | {total} |\n", class_counts(&counts)));
    }
    out.push_str(&format!(
        "| **All** | {} | **{}** |\n\n",
        class_counts(&report.counts),
        report.rows.len()
    ));

    out.push_str("### 2.2 By family\n\n");
    out.push_str("| Family | implemented | partial-with-deviation | unsupported | not-applicable | rows |\n| --- | --- | --- | --- | --- | --- |\n");
    for (family, counts) in &report.families {
        let total: usize = counts.iter().sum();
        out.push_str(&format!(
            "| {family} | {} | {total} |\n",
            class_counts(counts)
        ));
    }
    out.push('\n');

    out.push_str(&format!(
        "## 3. Implemented ({})\n\n",
        report.counts[CompatibilityClass::Implemented.index()]
    ));
    out.push_str("| ID | Family | Wave | Surface | Evidence |\n| --- | --- | --- | --- | --- |\n");
    for classified in &report.rows {
        if classified.class != CompatibilityClass::Implemented {
            continue;
        }
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} |\n",
            classified.row.id,
            classified.row.family,
            classified.row.wave,
            cell(&classified.row.feature),
            cell(&classified.detail)
        ));
    }
    out.push('\n');

    out.push_str(&format!(
        "## 4. Partial with deviation ({})\n\n",
        report.counts[CompatibilityClass::PartialWithDeviation.index()]
    ));
    out.push_str("| ID | Family | Wave | Status | Surface | Named deviation |\n| --- | --- | --- | --- | --- | --- |\n");
    for classified in &report.rows {
        if classified.class != CompatibilityClass::PartialWithDeviation {
            continue;
        }
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} |\n",
            classified.row.id,
            classified.row.family,
            classified.row.wave,
            classified.row.status,
            cell(&classified.row.feature),
            cell(&classified.detail)
        ));
    }
    out.push('\n');

    out.push_str(&format!(
        "## 5. Unsupported ({})\n\n",
        report.counts[CompatibilityClass::Unsupported.index()]
    ));
    out.push_str("| ID | Family | Wave | Surface | Reason |\n| --- | --- | --- | --- | --- |\n");
    for classified in &report.rows {
        if classified.class != CompatibilityClass::Unsupported {
            continue;
        }
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} |\n",
            classified.row.id,
            classified.row.family,
            classified.row.wave,
            cell(&classified.row.feature),
            cell(&classified.detail)
        ));
    }
    out.push('\n');

    out.push_str(&format!(
        "## 6. Not applicable ({})\n\n",
        report.counts[CompatibilityClass::NotApplicable.index()]
    ));
    out.push_str("| ID | Family | Wave | Surface | Exclusion |\n| --- | --- | --- | --- | --- |\n");
    for classified in &report.rows {
        if classified.class != CompatibilityClass::NotApplicable {
            continue;
        }
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} |\n",
            classified.row.id,
            classified.row.family,
            classified.row.wave,
            cell(&classified.row.feature),
            cell(&classified.detail)
        ));
    }
    out.push('\n');

    out.push_str("## 7. Differential testing statement\n\n");
    out.push_str("No differential run against a ClickHouse server exists in CI: this gate starts no ClickHouse binary and compares no result against it (`FR-CH-276`). The gap is recorded, not hidden — `CH-OPS-018` stays `NOT INVESTIGATED`. Every `implemented` claim therefore rests on the wave gate named in its evidence, not on a differential result.\n\n");

    out.push_str("## 8. `015` ceiling consistency\n\n");
    out.push_str("### 8.1 MUST areas\n\n");
    out.push_str("| `015` MUST statement | Rows | implemented | partial-with-deviation | unsupported | not-applicable | Verdict |\n| --- | --- | --- | --- | --- | --- | --- |\n");
    for verdict in &must {
        let verdict_text = if verdict.is_debt() {
            "ceiling debt — no implemented row"
        } else if verdict.counts[CompatibilityClass::PartialWithDeviation.index()] > 0 {
            "covered with named deviations"
        } else {
            "covered"
        };
        out.push_str(&format!(
            "| {} | {} | {} | {verdict_text} |\n",
            cell(verdict.statement),
            verdict.rows,
            class_counts(&verdict.counts)
        ));
    }
    out.push('\n');
    if debt.is_empty() {
        out.push_str("No `015` MUST area is debt.\n\n");
    } else {
        out.push_str("Ceiling debt (`015` MUST, no implemented matrix row):\n\n");
        for verdict in &debt {
            out.push_str(&format!(
                "- **{}** — rows {}\n",
                verdict.statement,
                area_label(verdict)
            ));
        }
        out.push('\n');
    }

    out.push_str("### 8.2 MUST NOT areas\n\n");
    out.push_str("| `015` MUST NOT statement | Rows | Classified | Not implemented |\n| --- | --- | --- | --- |\n");
    for verdict in &must_not {
        let classes: Vec<String> = verdict
            .ids
            .iter()
            .filter_map(|id| {
                report
                    .rows
                    .iter()
                    .find(|classified| classified.row.id == *id)
                    .map(|classified| format!("{id} {}", classified.class.as_str()))
            })
            .collect();
        out.push_str(&format!(
            "| {} | {} | {} | {} |\n",
            cell(verdict.statement),
            verdict.rows,
            cell(&classes.join(", ")),
            if verdict.counts[CompatibilityClass::Implemented.index()] == 0 {
                "yes"
            } else {
                "no"
            }
        ));
    }
    out.push('\n');
    out.push_str("No MUST NOT area is classified implemented: each excluded surface is either absent (`not-applicable`) or refused by a named error (`partial-with-deviation`).\n");
    out
}

/// Compare the rendered report with the checked-in artifact.
pub fn check_compatibility_artifact(report: &CompatibilityReport) -> Vec<String> {
    let path = compatibility_report_path();
    match std::fs::read_to_string(&path) {
        Ok(checked_in) => {
            let rendered = render(report);
            if checked_in == rendered {
                Vec::new()
            } else {
                vec![format!(
                    "{}: differs from the rendered report; regenerate it with `ch-matrix --write-compatibility-report`",
                    path.display()
                )]
            }
        }
        Err(error) => vec![format!("{}: {error}", path.display())],
    }
}
