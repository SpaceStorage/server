//! `021` T152 — `jobs { rollup … }` parse + validation.
//!
//! A rollup declaration names its container, source selector, window interval,
//! pinned functions and the resolution value. The interval is a duration; the
//! function set and the interval are validated, and the same resolution cannot
//! be declared twice for one container (`021` FR-118).

use std::path::Path;

use spacestorage_config::{ConfigError, NodeConfig, ValidateOptions, parse_validate};

const BASE: &str = "disable admin;\ndisable admin-http;\n";

fn parse(text: &str) -> Result<NodeConfig, Vec<ConfigError>> {
    parse_validate(
        text,
        Path::new("rollup-jobs.conf"),
        &[],
        &["admin", "admin-http", "prometheus"],
        ValidateOptions::fixtures_offline(),
    )
    .map(|(cfg, _)| cfg)
}

fn jobs(text: &str) -> Result<NodeConfig, Vec<ConfigError>> {
    parse(&format!("{BASE}{text}"))
}

fn error_codes(errors: &[ConfigError]) -> Vec<&str> {
    errors.iter().map(|error| error.code.as_str()).collect()
}

/// T152: the declaration parses every field the scheduled job needs, and a
/// missing `resolution` defaults to the rendered interval.
#[test]
fn t152_a_rollup_declaration_parses_every_field() {
    let cfg = jobs(
        r#"jobs {
  enabled on;
  rollup "five_minute" {
    container "metrics";
    selector "{job=\"app\"}";
    interval "5m";
    functions "sum,min";
    resolution "5m";
  }
  rollup "hourly" {
    container "metrics";
    selector "{job=\"app\"}";
    interval 1h;
    functions "avg" "quantile(0.99)";
  }
}
"#,
    )
    .expect("rollup jobs validate");
    assert_eq!(cfg.jobs.rollups.len(), 2);
    let first = &cfg.jobs.rollups[0];
    assert_eq!(first.name, "five_minute");
    assert_eq!(first.container, "metrics");
    assert_eq!(first.selector, r#"{job="app"}"#);
    assert_eq!(first.interval_ms, 300_000);
    assert_eq!(first.functions, vec!["sum", "min"]);
    assert_eq!(first.resolution, "5m");

    let second = &cfg.jobs.rollups[1];
    assert_eq!(second.interval_ms, 3_600_000);
    assert_eq!(second.functions, vec!["avg", "quantile(0.99)"]);
    assert_eq!(second.resolution, "1h", "the interval renders the default");
}

/// T152: an unsupported function, a zero interval and an empty declaration are
/// named refusals, never a silently dropped rule.
#[test]
fn t152_invalid_rollups_are_named_refusals() {
    let errors = jobs(
        r#"jobs {
  rollup "bad_fn" {
    container "metrics";
    selector "{job=\"app\"}";
    interval "5m";
    functions "topk";
  }
  rollup "bad_interval" {
    container "metrics";
    selector "{job=\"app\"}";
    interval 0s;
    functions "sum";
  }
  rollup "incomplete" {
    functions "sum";
  }
}
"#,
    )
    .expect_err("invalid rollups must be refused");
    let codes = error_codes(&errors);
    assert!(codes.contains(&"rollup_job_invalid"), "{errors:?}");
    let rendered = errors
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rendered.contains("topk"), "{rendered}");
    assert!(rendered.contains("bad_interval"), "{rendered}");
    assert!(rendered.contains("incomplete"), "{rendered}");
    assert!(rendered.contains("container"), "{rendered}");
}

/// T152: one resolution per container — a second declaration of `5m` in the
/// same container is refused naming both jobs.
#[test]
fn t152_a_duplicate_resolution_per_container_is_refused() {
    let errors = jobs(
        r#"jobs {
  rollup "a" { container "metrics"; selector "{job=\"app\"}"; interval "5m"; functions "sum"; }
  rollup "b" { container "metrics"; selector "{job=\"app\"}"; interval "5m"; functions "min"; }
}
"#,
    )
    .expect_err("duplicate resolutions must be refused");
    assert!(
        error_codes(&errors).contains(&"rollup_job_invalid"),
        "{errors:?}"
    );
    let rendered = errors
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rendered.contains("'a'"), "{rendered}");
    assert!(rendered.contains("'b'"), "{rendered}");
    assert!(rendered.contains("metrics"), "{rendered}");
}

/// T152: a quantile outside `[0,1]` is not a supported rollup function.
#[test]
fn t152_quantile_must_be_in_the_unit_interval() {
    jobs(
        r#"jobs {
  rollup "ok" { container "metrics"; selector "{job=\"app\"}"; interval "5m"; functions "quantile(0.5)"; }
}
"#,
    )
    .expect("a valid quantile");
    let errors = jobs(
        r#"jobs {
  rollup "bad" { container "metrics"; selector "{job=\"app\"}"; interval "5m"; functions "quantile(1.5)"; }
}
"#,
    )
    .expect_err("an out-of-range quantile must be refused");
    assert!(
        error_codes(&errors).contains(&"rollup_job_invalid"),
        "{errors:?}"
    );
}
