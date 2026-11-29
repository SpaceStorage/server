//! Rollup rules, the `resolution` label and watermark scheduling (`021` FR-118;
//! T143/T147/T149/T154).
//!
//! A rollup is **not** a second storage shape: it is an ordinary sample of an
//! ordinary series that carries the container's reserved `resolution` label, so
//! `(series, ts)` can never collide with the raw series (`021` R13). The
//! materializer is the only writer allowed to stamp that label; every user write
//! surface refuses it at the shared choke point ([`crate::write_bounds`]).
//!
//! ## Windows
//!
//! A window is `[start, start + interval)` and is **closed** when
//! `start + interval <= now`. The scheduled job processes only closed windows, so
//! an open window is never materialized from partial data. Window starts are
//! epoch-aligned ([`crate::eval::aggregate::window_start`]), which also puts them
//! on the partition grid whenever the interval divides the partition interval.
//!
//! ## Watermarks
//!
//! [`RollupWatermarks`] records the **start of the last fully processed window**
//! per stable rule id. It is written only after the materialization's WAL record
//! is durable (`021` FR-081/FR-118), so a crash before the write recomputes the
//! window idempotently. The file is `rollups.json` under the container directory.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use spacestorage_query::AggFn;

use crate::RangeSeries;
use crate::error::TimeseriesError;
use crate::eval::aggregate::{
    Grouping, fold_series, validate_function, validate_window, window_start,
};
use crate::model::options::render_duration;
use crate::model::selector::Matcher;
use crate::model::series::Labels;

/// The file name a persistent container stores its rollup watermarks in.
pub const WATERMARK_FILE: &str = "rollups.json";
/// The watermark file format version.
pub const WATERMARK_VERSION: u32 = 1;

/// One per-window function a rule may declare.
///
/// This is the pinned rollup set from `021` data-model §13: the nine scalar
/// aggregations plus `last`. Selection/fan-out/group-relative aggregations are
/// not rollups — they either need the whole group or are not a value.
pub fn validate_rollup_function(
    function: &crate::eval::aggregate::WindowFn,
) -> Result<(), TimeseriesError> {
    match function {
        crate::eval::aggregate::WindowFn::Last => Ok(()),
        crate::eval::aggregate::WindowFn::Agg(function) => {
            validate_function(function)?;
            match function {
                AggFn::Avg
                | AggFn::Sum
                | AggFn::Min
                | AggFn::Max
                | AggFn::Count
                | AggFn::Stddev
                | AggFn::Stdvar
                | AggFn::Quantile { .. } => Ok(()),
                other => Err(TimeseriesError::UnsupportedWindow {
                    window: format!("rollup function {}", other.canonical_name()),
                    supported: "avg, sum, min, max, count, last, stddev, stdvar, quantile".into(),
                }),
            }
        }
    }
}

/// The lifecycle state of a scheduled rollup rule (`021` data-model §13).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RollupState {
    Idle,
    Running,
    Failed,
}

impl RollupState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::Failed => "failed",
        }
    }
}

/// One declared rollup rule (`021` data-model §13).
#[derive(Debug, Clone, PartialEq)]
pub struct RollupRule {
    /// Stable across restarts; the watermark is keyed by it.
    pub rule_id: String,
    /// The raw series the rule reads.
    pub source_matchers: Vec<Matcher>,
    /// The rollup window.
    pub interval_ms: i64,
    /// One output series per function.
    pub functions: Vec<crate::eval::aggregate::WindowFn>,
    /// The reserved-label value every materialized sample carries.
    pub resolution: String,
    /// The start of the last fully processed window, when known.
    pub watermark_ms: Option<i64>,
    /// The scheduled job's state.
    pub state: RollupState,
}

impl RollupRule {
    /// Parse one declaration: `<interval>:<fn>[,<fn>…][@<selector>]`.
    ///
    /// Examples: `5m:sum`, `1h:avg,min,max`, `5m:sum@__name__=http_requests_total`.
    /// The resolution defaults to the rendered interval (`5m`, `1h`), which is the
    /// documented default value. A malformed declaration is refused naming the
    /// declaration, never silently ignored.
    pub fn parse(declaration: &str) -> Result<Self, TimeseriesError> {
        let declaration = declaration.trim();
        let (body, selector) = match declaration.split_once('@') {
            Some((body, selector)) => (body.trim(), Some(selector.trim())),
            None => (declaration, None),
        };
        let Some((interval, functions)) = body.split_once(':') else {
            return Err(refuse_declaration(
                declaration,
                "expected `<interval>:<fn>[,<fn>...]`",
            ));
        };
        let interval_ms = crate::model::options::parse_duration_ms(interval)?;
        validate_window(interval_ms)?;
        let mut parsed = Vec::new();
        for name in functions.split(',') {
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            if name == "last" {
                parsed.push(crate::eval::aggregate::WindowFn::Last);
                continue;
            }
            let function = name
                .parse::<AggFn>()
                .map_err(|error| refuse_declaration(declaration, &error.to_string()))?;
            parsed.push(crate::eval::aggregate::WindowFn::Agg(function));
        }
        if parsed.is_empty() {
            return Err(refuse_declaration(
                declaration,
                "at least one rollup function is required",
            ));
        }
        for function in &parsed {
            validate_rollup_function(function)?;
        }
        let source_matchers = match selector {
            Some(selector) if !selector.is_empty() => parse_source_selector(selector)?,
            _ => vec![Matcher::new(
                "__name__",
                crate::model::selector::MatchOp::Regex,
                ".+",
            )?],
        };
        let resolution = render_duration(interval_ms);
        Ok(Self {
            rule_id: rule_id(interval_ms, &parsed),
            source_matchers,
            interval_ms,
            functions: parsed,
            resolution,
            watermark_ms: None,
            state: RollupState::Idle,
        })
    }

    /// A rule with an explicit resolution value (the declared form).
    pub fn with_resolution(mut self, resolution: impl Into<String>) -> Self {
        self.resolution = resolution.into();
        self
    }

    /// A rule with an explicit source selector.
    pub fn with_source_matchers(mut self, matchers: Vec<Matcher>) -> Self {
        self.source_matchers = matchers;
        self
    }

    /// The window start a timestamp belongs to.
    pub fn align(&self, ts: i64) -> i64 {
        window_start(ts, self.interval_ms)
    }

    /// The exclusive end of the window that starts at `start`.
    pub fn window_end(&self, start: i64) -> i64 {
        start.saturating_add(self.interval_ms)
    }

    /// Whether the window is closed at `now` (`start + interval <= now`).
    pub fn is_closed(&self, start: i64, now: i64) -> bool {
        self.window_end(start) <= now
    }

    /// The exclusive end of the newest closed window at `now`.
    ///
    /// `now = 10:00` with a `5m` interval yields `10:00` (the `[09:55,10:00)`
    /// window is closed); `now = 10:01` also yields `10:00`.
    pub fn closed_end(&self, now: i64) -> i64 {
        now - now.rem_euclid(self.interval_ms)
    }

    /// The first window start the next tick has to process, given `from`.
    ///
    /// `from` is inclusive and is aligned down to the rule's grid, so a caller
    /// that asks for `[from, to)` never materializes a partial window.
    pub fn first_window(&self, from: i64) -> i64 {
        self.align(from)
    }

    /// Move the rule to `running`. A tick must go through this transition; a
    /// rule that fails is observable as `failed` rather than silently idle.
    pub fn begin(&mut self) {
        self.state = RollupState::Running;
    }

    /// Complete a successful tick and advance the watermark.
    pub fn complete(&mut self, last_window_start: i64) {
        self.watermark_ms = Some(last_window_start);
        self.state = RollupState::Idle;
    }

    /// Record a failed tick without advancing the watermark.
    pub fn fail(&mut self) {
        self.state = RollupState::Failed;
    }

    /// Whether the next tick has a closed window left to process.
    pub fn has_work(&self, now: i64, from: i64) -> bool {
        let next = match self.watermark_ms {
            Some(watermark) => watermark.saturating_add(self.interval_ms),
            None => self.first_window(from),
        };
        next.saturating_add(self.interval_ms) <= now
    }
}

fn refuse_declaration(declaration: &str, reason: &str) -> TimeseriesError {
    TimeseriesError::UnsupportedWindow {
        window: format!("rollup={declaration}"),
        supported: reason.to_string(),
    }
}

fn parse_source_selector(selector: &str) -> Result<Vec<Matcher>, TimeseriesError> {
    let mut matchers = Vec::new();
    for part in selector.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        matchers.push(Matcher::parse(part)?);
    }
    if matchers.is_empty() {
        return Err(TimeseriesError::InvalidMatcher {
            matcher: selector.to_string(),
            reason: "a rollup source selector needs at least one matcher".into(),
        });
    }
    Ok(matchers)
}

fn rule_id(interval_ms: i64, functions: &[crate::eval::aggregate::WindowFn]) -> String {
    let names = functions
        .iter()
        .map(|function| function.name())
        .collect::<Vec<_>>()
        .join(",");
    format!("rollup-{interval_ms}-{names}")
}

/// Parse and validate the container's declared rules.
///
/// Two rules cannot share a stable id or a `resolution` value: either would make
/// `(series, ts, resolution)` ambiguous. The refusal names the label and both
/// values, so an operator can see exactly which declaration collides.
pub fn resolve_rules(declarations: &[String]) -> Result<Vec<RollupRule>, TimeseriesError> {
    let mut rules: Vec<RollupRule> = Vec::new();
    for declaration in declarations {
        let rule = RollupRule::parse(declaration)?;
        if let Some(existing) = rules.iter().find(|existing| {
            existing.rule_id == rule.rule_id || existing.resolution == rule.resolution
        }) {
            return Err(TimeseriesError::RollupResolutionConflict {
                label: existing.resolution.clone(),
                resolution: format!("{} (conflicts with {})", rule.resolution, existing.rule_id),
            });
        }
        rules.push(rule);
    }
    Ok(rules)
}

/// One materialized rollup series: the source labels plus the reserved label and
/// the `<name>:<fn>` metric name.
#[derive(Debug, Clone, PartialEq)]
pub struct RollupSeries {
    pub labels: Labels,
    pub samples: Vec<(i64, f64)>,
}

/// Materialize every declared function over the selected series.
///
/// This is the one implementation the on-demand `downsample` and the scheduled
/// job share, so the two can never disagree. It runs on the caller's thread: the
/// engine calls it inside [`crate::blocking::offload`], never on a Tokio worker.
pub fn materialize(
    selection: &[RangeSeries],
    interval_ms: i64,
    functions: &[crate::eval::aggregate::WindowFn],
    resolution_label: &str,
    resolution: &str,
) -> Result<Vec<RollupSeries>, TimeseriesError> {
    validate_window(interval_ms)?;
    let mut outputs = Vec::new();
    for function in functions {
        validate_rollup_function(function)?;
        let folded = fold_series(selection, interval_ms, function, &Grouping::None);
        for entry in folded {
            let name = entry.labels.metric_name().unwrap_or("rollup").to_string();
            let labels = entry
                .labels
                .with_metric_name(format!("{name}:{}", function.name()))?
                .with_label(resolution_label.to_string(), resolution.to_string())?;
            outputs.push(RollupSeries {
                labels,
                samples: entry
                    .samples
                    .iter()
                    .filter_map(|sample| sample.as_f64().map(|value| (sample.ts, value)))
                    .collect(),
            });
        }
    }
    outputs.sort_by_key(|entry| entry.labels.canonical_key());
    Ok(outputs)
}

/// The reported outcome of one scheduled rollup tick (`021` T151).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollupTickOutcome {
    /// Rules that had at least one closed window and ran.
    pub rules_run: usize,
    /// Closed windows materialized across every rule.
    pub windows: usize,
    /// Rollup samples written.
    pub materialized: usize,
    /// The highest write ordinal the materialization reached (a WAL LSN in
    /// persistent mode).
    pub lsn: u64,
    /// The context the tick's work ran in; `OffWorker` is the invariant.
    pub context: crate::blocking::ExecContext,
}

/// The persisted watermark set (`rollups.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollupWatermarks {
    pub version: u32,
    /// Rule id → the start of the last fully processed window.
    pub watermarks: BTreeMap<String, i64>,
}

impl Default for RollupWatermarks {
    fn default() -> Self {
        Self {
            version: WATERMARK_VERSION,
            watermarks: BTreeMap::new(),
        }
    }
}

impl RollupWatermarks {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, rule_id: &str) -> Option<i64> {
        self.watermarks.get(rule_id).copied()
    }

    /// Advance a watermark. It never moves backwards: a replayed or out-of-order
    /// tick cannot make the job recompute an older window.
    pub fn advance(&mut self, rule_id: &str, window_start: i64) {
        let entry = self
            .watermarks
            .entry(rule_id.to_string())
            .or_insert(window_start);
        *entry = (*entry).max(window_start);
    }

    /// Load the file, or an empty set when it does not exist yet.
    pub fn load(path: &Path) -> Result<Self, TimeseriesError> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Self::new()),
            Err(error) => {
                return Err(TimeseriesError::Storage {
                    detail: format!("rollup watermarks {}: {error}", path.display()),
                });
            }
        };
        let parsed: Self =
            serde_json::from_str(&text).map_err(|error| TimeseriesError::Storage {
                detail: format!("rollup watermarks {}: {error}", path.display()),
            })?;
        if parsed.version > WATERMARK_VERSION {
            return Err(TimeseriesError::Storage {
                detail: format!(
                    "rollup watermarks {}: version {} is newer than {WATERMARK_VERSION}",
                    path.display(),
                    parsed.version
                ),
            });
        }
        Ok(parsed)
    }

    /// Persist atomically (`tmp` + rename), so a crash leaves the previous file.
    pub fn save(&self, path: &Path) -> Result<(), TimeseriesError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| TimeseriesError::Storage {
                detail: format!("rollup watermarks dir {}: {error}", parent.display()),
            })?;
        }
        let body = serde_json::to_vec_pretty(self).map_err(|error| TimeseriesError::Storage {
            detail: format!("rollup watermarks: {error}"),
        })?;
        let temporary = path.with_extension("json.tmp");
        std::fs::write(&temporary, &body).map_err(|error| TimeseriesError::Storage {
            detail: format!("rollup watermarks {}: {error}", temporary.display()),
        })?;
        std::fs::rename(&temporary, path).map_err(|error| TimeseriesError::Storage {
            detail: format!("rollup watermarks {}: {error}", path.display()),
        })?;
        if let Some(parent) = path.parent() {
            crate::part::sync_dir(parent)?;
        }
        Ok(())
    }
}

/// The path of the watermark file inside a container directory.
pub fn watermark_path(dir: &Path) -> PathBuf {
    dir.join(WATERMARK_FILE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval::aggregate::WindowFn;
    use crate::model::sample::{Sample, SampleValue};

    const MINUTE: i64 = 60_000;

    fn rule(declaration: &str) -> RollupRule {
        RollupRule::parse(declaration).unwrap()
    }

    fn series(name: &str, samples: &[(i64, f64)]) -> RangeSeries {
        RangeSeries {
            labels: Labels::new([
                ("__name__".to_string(), name.to_string()),
                ("job".to_string(), "app".to_string()),
            ])
            .unwrap(),
            samples: samples
                .iter()
                .map(|(ts, value)| Sample::new(*ts, SampleValue::F64(*value)))
                .collect(),
        }
    }

    /// T143: a rule produces the source label set plus the configurable
    /// `resolution` label, and the different label set is a different series id.
    #[test]
    fn t143_a_rule_stamps_the_reserved_label_and_changes_the_series_identity() {
        let rule = rule("5m:sum").with_resolution("5m");
        let raw = series("m", &[(0, 1.0), (MINUTE, 2.0)]);
        let raw_id = crate::series_id(&raw.labels);
        let outputs = materialize(
            &[raw],
            rule.interval_ms,
            &rule.functions,
            "resolution",
            &rule.resolution,
        )
        .unwrap();
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0].labels.get("resolution"), Some("5m"));
        assert_eq!(outputs[0].labels.metric_name(), Some("m:sum"));
        assert_eq!(outputs[0].samples, vec![(0, 3.0)]);
        assert_ne!(crate::series_id(&outputs[0].labels), raw_id);
        // A container that renames the reserved label honours that name.
        let renamed = materialize(
            &[series("m", &[(0, 1.0)])],
            rule.interval_ms,
            &rule.functions,
            "level",
            "5m",
        )
        .unwrap();
        assert_eq!(renamed[0].labels.get("level"), Some("5m"));
        assert_eq!(renamed[0].labels.get("resolution"), None);
    }

    /// T143: materialization is idempotent at `(series, ts, resolution)`.
    #[test]
    fn t143_materialization_is_idempotent_at_the_resolution_key() {
        let rule = rule("5m:sum");
        let input = [series("m", &[(0, 1.0), (MINUTE, 2.0)])];
        let first = materialize(
            &input,
            rule.interval_ms,
            &rule.functions,
            "resolution",
            &rule.resolution,
        )
        .unwrap();
        let second = materialize(
            &input,
            rule.interval_ms,
            &rule.functions,
            "resolution",
            &rule.resolution,
        )
        .unwrap();
        assert_eq!(first, second, "same input, same keys, same values");
        assert_eq!(first[0].samples.len(), 1, "one sample per window");
    }

    /// T143: the watermark only advances after a successful transition.
    #[test]
    fn t143_the_watermark_advances_only_on_completion() {
        let mut rule = rule("5m:sum");
        assert_eq!(rule.watermark_ms, None);
        assert_eq!(rule.state, RollupState::Idle);
        rule.begin();
        assert_eq!(rule.state, RollupState::Running);
        assert_eq!(rule.watermark_ms, None);
        rule.fail();
        assert_eq!(rule.state, RollupState::Failed);
        assert_eq!(rule.watermark_ms, None, "a failure never advances it");
        rule.begin();
        rule.complete(600_000);
        assert_eq!(rule.state, RollupState::Idle);
        assert_eq!(rule.watermark_ms, Some(600_000));
    }

    /// T147: intervals align to the partition grid when they divide it, and to
    /// the epoch otherwise; only closed windows are worked on.
    #[test]
    fn t147_windows_align_and_only_closed_windows_are_processed() {
        let day = 86_400_000;
        let dividing = rule("1h:sum");
        assert_eq!(day % dividing.interval_ms, 0);
        // A partition start is also a window start when the interval divides it.
        let partition_start = 3 * day;
        assert_eq!(dividing.align(partition_start + 1), partition_start);
        assert_eq!(dividing.align(partition_start), partition_start);

        let non_dividing = rule("7d:sum");
        assert_ne!(day % non_dividing.interval_ms, 0);
        // The epoch grid still gives a deterministic start.
        assert_eq!(non_dividing.align(day), 0);

        assert!(dividing.is_closed(0, 60 * MINUTE));
        assert!(!dividing.is_closed(0, 60 * MINUTE - 1));
        let five = rule("5m:sum");
        assert!(five.is_closed(0, 5 * MINUTE));
        assert!(!five.is_closed(0, 5 * MINUTE - 1));
        assert_eq!(five.closed_end(10 * MINUTE), 10 * MINUTE);
        assert_eq!(five.closed_end(10 * MINUTE + 1), 10 * MINUTE);
    }

    /// T147: every declared function is inside the pinned set; a rule with no
    /// function or an unsupported one is refused.
    #[test]
    fn t147_the_declared_function_set_is_pinned() {
        for name in [
            "avg", "sum", "min", "max", "count", "last", "stddev", "stdvar",
        ] {
            let parsed = rule(&format!("5m:{name}"));
            assert_eq!(parsed.functions.len(), 1);
        }
        assert!(rule("5m:quantile(0.99)").functions.len() == 1);
        assert!(RollupRule::parse("5m:topk(3)").is_err());
        assert!(RollupRule::parse("5m:median").is_err());
        assert!(RollupRule::parse("5m:").is_err());
        assert!(RollupRule::parse("0m:sum").is_err());
        assert!(RollupRule::parse("5m not-a-declaration").is_err());
    }

    /// T147: the state is one of `idle`, `running`, `failed`, and a restart
    /// resumes at the persisted watermark without recomputing a closed window.
    #[test]
    fn t147_the_state_machine_and_restart_resume_at_the_watermark() {
        let mut rules = resolve_rules(&["5m:sum".into()]).unwrap();
        let mut watermarks = RollupWatermarks::new();
        let now = 10 * MINUTE;
        let first = rules[0].first_window(0);
        assert_eq!(first, 0);
        assert!(rules[0].has_work(now, 0));
        rules[0].begin();
        rules[0].complete(5 * MINUTE);
        watermarks.advance(&rules[0].rule_id, 5 * MINUTE);
        assert_eq!(rules[0].state, RollupState::Idle);

        // A restart rebuilds the rule from the same declaration and loads the
        // persisted watermark: the closed window is not recomputed.
        let mut restarted = resolve_rules(&["5m:sum".into()]).unwrap();
        let loaded = RollupWatermarks {
            version: WATERMARK_VERSION,
            watermarks: watermarks.watermarks.clone(),
        };
        let resumed = loaded.get(&restarted[0].rule_id).unwrap();
        restarted[0].watermark_ms = Some(resumed);
        assert_eq!(restarted[0].watermark_ms, Some(5 * MINUTE));
        assert_eq!(restarted[0].state, RollupState::Idle);
        assert!(
            !restarted[0].has_work(now, 0),
            "the window that closed exactly at `now` was already completed"
        );
        assert!(
            restarted[0].has_work(15 * MINUTE, 0),
            "the next window opens"
        );
    }

    /// T147: two rules cannot share a resolution value or a stable id.
    #[test]
    fn t147_duplicate_rule_resolutions_are_refused_naming_both() {
        let error = resolve_rules(&["5m:sum".into(), "5m:min".into()]).unwrap_err();
        match error {
            TimeseriesError::RollupResolutionConflict { label, resolution } => {
                assert_eq!(label, "5m");
                assert!(resolution.contains("5m"));
            }
            other => panic!("expected RollupResolutionConflict, got {other}"),
        }
        let distinct = resolve_rules(&["5m:sum".into(), "1h:sum".into()]).unwrap();
        assert_eq!(distinct.len(), 2);
    }

    /// T154: watermarks round-trip through the atomic file and never move back.
    #[test]
    fn t154_watermarks_round_trip_and_never_move_backwards() {
        let dir = tempfile::tempdir().unwrap();
        let path = watermark_path(dir.path());
        assert_eq!(RollupWatermarks::load(&path).unwrap().watermarks.len(), 0);

        let mut watermarks = RollupWatermarks::new();
        watermarks.advance("rollup-300000-sum", 300_000);
        watermarks.advance("rollup-300000-sum", 600_000);
        watermarks.advance("rollup-300000-sum", 300_000);
        watermarks.save(&path).unwrap();

        let loaded = RollupWatermarks::load(&path).unwrap();
        assert_eq!(loaded.get("rollup-300000-sum"), Some(600_000));
        assert_eq!(loaded.version, WATERMARK_VERSION);
    }
}
