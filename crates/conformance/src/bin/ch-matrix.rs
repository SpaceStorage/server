//! `ch-matrix` — validate the `025` feature matrix (`contracts/feature-matrix.md`).
//!
//! Run with `--check` to validate the checked-in JSON, its rendered Markdown and
//! the compatibility report (`T215`). Run with `--write-compatibility-report` to
//! regenerate the report from the JSON. Exits non-zero and prints every problem
//! when the matrix is inconsistent.

use spacestorage_conformance::ch_matrix;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let write_report = args.iter().any(|arg| arg == "--write-compatibility-report");
    if write_report {
        return match ch_matrix::compatibility_report() {
            Ok(report) => {
                let path = ch_matrix::compatibility_report_path();
                match std::fs::write(&path, ch_matrix::render(&report)) {
                    Ok(()) => {
                        println!("wrote {}", path.display());
                        ExitCode::SUCCESS
                    }
                    Err(error) => {
                        eprintln!("{}: {error}", path.display());
                        ExitCode::FAILURE
                    }
                }
            }
            Err(errors) => {
                eprintln!("compatibility report is inconsistent:");
                for error in &errors {
                    eprintln!("  - {error}");
                }
                ExitCode::FAILURE
            }
        };
    }
    if !args.iter().any(|arg| arg == "--check") {
        eprintln!("usage: ch-matrix --check | --write-compatibility-report");
        return ExitCode::from(2);
    }
    match ch_matrix::check_repo() {
        Ok(report) => {
            print!("{}", ch_matrix::summary(&report));
            match ch_matrix::compatibility_report() {
                Ok(classified) => {
                    let mut problems = ch_matrix::check_compatibility_artifact(&classified);
                    problems.extend(ch_matrix::validate_compatibility(&classified));
                    if problems.is_empty() {
                        println!(
                            "compatibility-report: {} rows classified",
                            classified.rows.len()
                        );
                        ExitCode::SUCCESS
                    } else {
                        eprintln!("compatibility report is inconsistent:");
                        for problem in problems {
                            eprintln!("  - {problem}");
                        }
                        ExitCode::FAILURE
                    }
                }
                Err(errors) => {
                    eprintln!("compatibility report is inconsistent:");
                    for error in errors {
                        eprintln!("  - {error}");
                    }
                    ExitCode::FAILURE
                }
            }
        }
        Err(errors) => {
            eprintln!("feature-matrix is inconsistent:");
            for error in errors {
                eprintln!("  - {error}");
            }
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        path
    }

    fn json_with(rows: &str, families: &str) -> String {
        format!(
            "{{\"families\":{{{families}}},\"rows\":[{rows}]}}"
        )
    }

    fn row(id: &str, family: &str, wave: &str, status: &str, reference: &str) -> String {
        format!(
            "{{\"id\":\"{id}\",\"family\":\"{family}\",\"feature\":\"f\",\"reference\":\"{reference}\",\"product_mapping\":\"m\",\"wave\":\"{wave}\",\"status\":\"{status}\",\"notes\":\"\"}}"
        )
    }

    #[test]
    fn matrix_rejects_unknown_status_and_missing_reference() {
        let dir = tempfile::tempdir().unwrap();
        let json = write(
            dir.path(),
            "m.json",
            &json_with(
                &format!(
                    "{},{}",
                    row("CH-SQL-001", "SQL", "W1", "BOGUS", "https://example.invalid"),
                    row("CH-SQL-002", "SQL", "W1", "INVESTIGATED", "")
                ),
                "\"SQL\":2",
            ),
        );
        let md = write(dir.path(), "m.md", "");
        let errors = ch_matrix::check_files(&json, &md).unwrap_err();
        assert!(
            errors.iter().any(|error| error.contains("BOGUS")),
            "{errors:?}"
        );
        assert!(
            errors.iter().any(|error| error.contains("reference is empty")),
            "{errors:?}"
        );
    }

    #[test]
    fn matrix_rejects_duplicate_id_and_md_json_drift() {
        let dir = tempfile::tempdir().unwrap();
        let json = write(
            dir.path(),
            "m.json",
            &json_with(
                &format!(
                    "{},{}",
                    row("CH-SQL-001", "SQL", "W1", "INVESTIGATED", "https://example.invalid"),
                    row("CH-SQL-001", "SQL", "W1", "INVESTIGATED", "https://example.invalid")
                ),
                "\"SQL\":1",
            ),
        );
        let md = write(
            dir.path(),
            "m.md",
            "| ID | Family | Feature | Reference | Product mapping | Wave | Status | Notes |\n| --- | --- | --- | --- | --- | --- | --- | --- |\n| CH-SQL-001 | SQL | f | https://example.invalid | m | W2 | INVESTIGATED |  |\n",
        );
        let errors = ch_matrix::check_files(&json, &md).unwrap_err();
        assert!(
            errors.iter().any(|error| error.contains("duplicate id CH-SQL-001")),
            "{errors:?}"
        );
        assert!(
            errors.iter().any(|error| error.contains("drift")),
            "{errors:?}"
        );
    }
}
