//! Matchers `= != =~ !~` and selector validation (`021` T071/T087; FR-024/FR-065;
//! data-model §5; R7).
//!
//! Regular expressions are **fully anchored** (`^(?:expr)$`): `host=~h` matches
//! the label value `h` and not `host1`. A malformed expression is refused naming
//! the matcher and the parse reason; nothing is executed.
//!
//! A selector carries the `005` query knobs it needs to be a complete request:
//! a required `timeout` and an optional `quorum` (`004`/`012`), neither of which
//! the engine redefines. A requested rollup level is applied as the label matcher
//! `resolution="<level>"` — never as an ad-hoc filter — so the label index can
//! resolve it and a raw query can never mix rollup series into its result
//! (FR-118).

use regex::Regex;

use spacestorage_placement::QuorumLevel;

use crate::error::TimeseriesError;
use crate::model::options::DEFAULT_RESOLUTION_LABEL;
use crate::model::series::Labels;

/// The default per-query timeout (`021` FR-065; `005` FR-023). A protocol
/// surface supplies its own value; the engine always has one.
pub const DEFAULT_TIMEOUT_MS: i64 = 30_000;

/// The four Prometheus matcher operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchOp {
    Eq,
    NotEq,
    Regex,
    NotRegex,
}

impl MatchOp {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Eq => "=",
            Self::NotEq => "!=",
            Self::Regex => "=~",
            Self::NotRegex => "!~",
        }
    }

    /// Parse an operator symbol.
    pub fn parse(symbol: &str) -> Option<Self> {
        match symbol {
            "=" => Some(Self::Eq),
            "!=" => Some(Self::NotEq),
            "=~" => Some(Self::Regex),
            "!~" => Some(Self::NotRegex),
            _ => None,
        }
    }

    /// Whether the operator's value is a regular expression.
    pub fn is_regex(self) -> bool {
        matches!(self, Self::Regex | Self::NotRegex)
    }
}

/// A validated label matcher (`021` FR-024).
#[derive(Debug, Clone)]
pub struct Matcher {
    pub name: String,
    pub op: MatchOp,
    pub value: String,
    /// The compiled anchored expression for `=~`/`!~`.
    regex: Option<Regex>,
}

impl PartialEq for Matcher {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && self.op == other.op && self.value == other.value
    }
}

impl Eq for Matcher {}

impl Matcher {
    /// Build a matcher, refusing an empty name or an invalid regex.
    pub fn new(
        name: impl Into<String>,
        op: MatchOp,
        value: impl Into<String>,
    ) -> Result<Self, TimeseriesError> {
        let name = name.into();
        let value = value.into();
        let rendered = format!("{name}{}{value}", op.as_str());
        if name.is_empty() {
            return Err(TimeseriesError::InvalidMatcher {
                matcher: rendered,
                reason: "empty matcher name".into(),
            });
        }
        let regex = if op.is_regex() {
            // Anchored so `=~` behaves like Prometheus, not like a substring.
            let anchored = format!("^(?:{value})$");
            Some(
                Regex::new(&anchored).map_err(|error| TimeseriesError::InvalidMatcher {
                    matcher: rendered.clone(),
                    reason: error.to_string(),
                })?,
            )
        } else {
            None
        };
        Ok(Self {
            name,
            op,
            value,
            regex,
        })
    }

    /// Parse one `name<op>value` matcher. `=~`/`!~` expressions are anchored; the
    /// value may be single- or double-quoted.
    pub fn parse(text: &str) -> Result<Self, TimeseriesError> {
        let text = text.trim();
        // Longest operators first so `=~` is not read as `=` with value `~…`.
        for symbol in ["!~", "=~", "!=", "="] {
            if let Some(at) = text.find(symbol) {
                let name = text[..at].trim();
                let raw = text[at + symbol.len()..].trim();
                let value = strip_quotes(raw);
                let op = MatchOp::parse(symbol).expect("known operator");
                return Self::new(name, op, value);
            }
        }
        Err(TimeseriesError::InvalidMatcher {
            matcher: text.to_string(),
            reason: "missing operator (=, !=, =~ or !~)".into(),
        })
    }

    /// Whether the label set satisfies this matcher.
    ///
    /// A missing label is the empty string, exactly as in Prometheus, so
    /// `host=""` matches a series without a `host` label.
    pub fn matches(&self, labels: &Labels) -> bool {
        self.matches_value(labels.get(&self.name).unwrap_or(""))
    }

    /// Whether a bare label value satisfies the operator and value.
    ///
    /// This is the single place `=~`/`!~` are evaluated, so the label index and
    /// a fallback scan can never disagree (`021` R7).
    pub fn matches_value(&self, actual: &str) -> bool {
        match self.op {
            MatchOp::Eq => actual == self.value,
            MatchOp::NotEq => actual != self.value,
            MatchOp::Regex => self
                .regex
                .as_ref()
                .is_some_and(|regex| regex.is_match(actual)),
            MatchOp::NotRegex => self
                .regex
                .as_ref()
                .is_some_and(|regex| !regex.is_match(actual)),
        }
    }
}

fn strip_quotes(raw: &str) -> String {
    let raw = raw.trim();
    if raw.len() >= 2 {
        let bytes = raw.as_bytes();
        let first = bytes[0];
        let last = bytes[raw.len() - 1];
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            return raw[1..raw.len() - 1].to_string();
        }
    }
    raw.to_string()
}

/// A selection over series and time (`021` data-model §5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selector {
    pub matchers: Vec<Matcher>,
    /// Inclusive lower bound.
    pub from: i64,
    /// Exclusive upper bound (`[from, to)`).
    pub to: i64,
    /// Selects one rollup level through the reserved label when set.
    pub resolution: Option<String>,
    /// The reserved label that carries the rollup level (container option,
    /// default `resolution`).
    pub resolution_label: String,
    /// The per-query timeout, always present (`021` FR-065).
    pub timeout_ms: i64,
    /// The optional `004`/`012` read-quorum knob, never redefined here.
    pub quorum: Option<QuorumLevel>,
}

impl Selector {
    /// Build a selector. At least one matcher is required and `to >= from`
    /// (`021` FR-024/FR-060).
    pub fn new(matchers: Vec<Matcher>, from: i64, to: i64) -> Result<Self, TimeseriesError> {
        if matchers.is_empty() {
            return Err(TimeseriesError::InvalidMatcher {
                matcher: "<selector>".into(),
                reason: "at least one matcher is required".into(),
            });
        }
        if to < from {
            return Err(TimeseriesError::UnsupportedWindow {
                window: format!("[{from},{to})"),
                supported: "to >= from".into(),
            });
        }
        Ok(Self {
            matchers,
            from,
            to,
            resolution: None,
            resolution_label: DEFAULT_RESOLUTION_LABEL.to_string(),
            timeout_ms: DEFAULT_TIMEOUT_MS,
            quorum: None,
        })
    }

    /// Parse matcher texts and build a selector.
    pub fn parse<'a>(
        texts: impl IntoIterator<Item = &'a str>,
        from: i64,
        to: i64,
    ) -> Result<Self, TimeseriesError> {
        let matchers = texts
            .into_iter()
            .map(Matcher::parse)
            .collect::<Result<Vec<_>, _>>()?;
        Self::new(matchers, from, to)
    }

    /// Select a rollup level through the reserved `resolution` label.
    pub fn with_resolution(mut self, resolution: impl Into<String>) -> Self {
        self.resolution = Some(resolution.into());
        self
    }

    /// Use the container's configured reserved label name instead of the
    /// default `resolution` (`021` FR-118).
    pub fn with_resolution_label(mut self, label: impl Into<String>) -> Self {
        self.resolution_label = label.into();
        self
    }

    /// Set the per-query timeout. A non-positive timeout is refused, never
    /// silently replaced by the default (`021` FR-065).
    pub fn with_timeout_ms(mut self, timeout_ms: i64) -> Result<Self, TimeseriesError> {
        if timeout_ms <= 0 {
            return Err(TimeseriesError::UnsupportedWindow {
                window: format!("timeout={timeout_ms}ms"),
                supported: "timeout > 0".into(),
            });
        }
        self.timeout_ms = timeout_ms;
        Ok(self)
    }

    /// Attach the optional `004`/`012` read-quorum level.
    pub fn with_quorum(mut self, quorum: QuorumLevel) -> Self {
        self.quorum = Some(quorum);
        self
    }

    /// The matchers the engine actually evaluates: the request's own matchers
    /// plus, when a rollup level is requested, the reserved-label matcher
    /// `resolution="<level>"` (`021` data-model §5).
    ///
    /// Applying the level as a matcher — instead of a separate filter — is what
    /// lets the label index resolve it and keeps a raw query from ever mixing
    /// rollup series into its result (`021` FR-118).
    pub fn effective_matchers(&self) -> Vec<Matcher> {
        let mut matchers = self.matchers.clone();
        if let Some(level) = &self.resolution {
            matchers.push(
                Matcher::new(self.resolution_label.clone(), MatchOp::Eq, level.clone())
                    .expect("a level is a literal label value, not an expression"),
            );
        }
        matchers
    }

    /// Whether a label set satisfies every matcher and the requested level.
    ///
    /// The level check is the reserved-label matcher of
    /// [`Self::effective_matchers`]. When the request names no level, no level
    /// filter is applied and every series the user matchers accept is visible —
    /// rollup series included, exactly as Prometheus sees them.
    pub fn matches(&self, labels: &Labels) -> bool {
        self.effective_matchers()
            .iter()
            .all(|matcher| matcher.matches(labels))
    }

    /// Whether a sample timestamp falls in `[from, to)`.
    pub fn contains_ts(&self, ts: i64) -> bool {
        self.from <= ts && ts < self.to
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(pairs: &[(&str, &str)]) -> Labels {
        Labels::new(
            pairs
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).to_string())),
        )
        .unwrap()
    }

    #[test]
    fn the_four_operators_match_with_prometheus_semantics() {
        let set = labels(&[("__name__", "http_requests_total"), ("host", "h1")]);
        assert!(
            Matcher::new("host", MatchOp::Eq, "h1")
                .unwrap()
                .matches(&set)
        );
        assert!(
            !Matcher::new("host", MatchOp::Eq, "h")
                .unwrap()
                .matches(&set)
        );
        assert!(
            Matcher::new("host", MatchOp::NotEq, "h2")
                .unwrap()
                .matches(&set)
        );
        assert!(
            Matcher::new("host", MatchOp::Regex, "h.")
                .unwrap()
                .matches(&set)
        );
        assert!(
            !Matcher::new("host", MatchOp::Regex, "h")
                .unwrap()
                .matches(&set)
        );
        assert!(
            Matcher::new("host", MatchOp::NotRegex, "h")
                .unwrap()
                .matches(&set)
        );
        // A missing label is the empty string.
        assert!(Matcher::new("nope", MatchOp::Eq, "").unwrap().matches(&set));
        assert!(
            !Matcher::new("nope", MatchOp::NotEq, "")
                .unwrap()
                .matches(&set)
        );
    }

    #[test]
    fn regexes_are_fully_anchored() {
        let set = labels(&[("host", "h1x")]);
        // Unanchored this would match; anchored it does not.
        assert!(
            !Matcher::new("host", MatchOp::Regex, "h1")
                .unwrap()
                .matches(&set)
        );
        assert!(
            Matcher::new("host", MatchOp::Regex, "h1.*")
                .unwrap()
                .matches(&set)
        );
        assert!(
            Matcher::new("host", MatchOp::Regex, "h[0-9]x")
                .unwrap()
                .matches(&set)
        );
    }

    #[test]
    fn malformed_matchers_are_refused_naming_the_matcher() {
        let empty = Matcher::new("", MatchOp::Eq, "v").unwrap_err();
        assert!(matches!(
            &empty,
            TimeseriesError::InvalidMatcher { matcher, .. } if matcher == "=v"
        ));

        let bad_regex = Matcher::new("host", MatchOp::Regex, "[").unwrap_err();
        assert!(bad_regex.to_string().starts_with("invalid_matcher"));
        assert!(bad_regex.to_string().contains("host=~["));

        let missing_op = Matcher::parse("host").unwrap_err();
        assert!(missing_op.to_string().contains("missing operator"));

        // Parsing handles all operators, the longest first, and quotes.
        assert_eq!(Matcher::parse("host!~h.*").unwrap().op, MatchOp::NotRegex);
        assert_eq!(Matcher::parse("host=~h.*").unwrap().value, "h.*");
        assert_eq!(Matcher::parse("host!=\"h1\"").unwrap().op, MatchOp::NotEq);
        assert_eq!(Matcher::parse("host='h1'").unwrap().value, "h1");
        assert_eq!(Matcher::parse("__name__=m").unwrap().name, "__name__");
    }

    #[test]
    fn a_selector_requires_a_matcher_and_an_ordered_window() {
        let ok = Selector::parse(["job=api"], 10, 20).unwrap();
        assert!(ok.contains_ts(10));
        assert!(!ok.contains_ts(20));
        assert_eq!(ok.resolution, None);

        let no_matchers = Selector::new(Vec::new(), 0, 1).unwrap_err();
        assert!(matches!(
            &no_matchers,
            TimeseriesError::InvalidMatcher { reason, .. } if reason.contains("at least one")
        ));

        let inverted = Selector::parse(["job=api"], 20, 10).unwrap_err();
        assert!(matches!(
            &inverted,
            TimeseriesError::UnsupportedWindow { window, .. } if window == "[20,10)"
        ));
    }

    #[test]
    fn a_selector_applies_the_reserved_level_filter_only_when_asked() {
        let raw = labels(&[("__name__", "m"), ("host", "h1")]);
        let rolled = labels(&[("__name__", "m"), ("host", "h1"), ("resolution", "5m")]);
        let selector = Selector::parse(["__name__=m"], 0, 10).unwrap();
        assert!(selector.matches(&raw));
        assert!(selector.matches(&rolled));

        let level = selector.with_resolution("5m");
        assert!(!level.matches(&raw));
        assert!(level.matches(&rolled));

        let other = Selector::parse(["__name__=m"], 0, 10)
            .unwrap()
            .with_resolution("1m");
        assert!(!other.matches(&rolled));
    }

    /// T071 (FR-024/FR-065; data-model §5): matcher validation, window
    /// validation, the level as a label matcher, and the required `timeout` with
    /// the optional `quorum`.
    #[test]
    fn t071_selector_validation_is_named_and_the_level_is_a_matcher() {
        // `{}` — no matcher at all — is refused, naming the selector.
        let empty = Selector::new(Vec::new(), 0, 10).unwrap_err();
        assert!(matches!(
            &empty,
            TimeseriesError::InvalidMatcher { matcher, reason }
                if matcher == "<selector>" && reason.contains("at least one")
        ));
        assert!(empty.to_string().starts_with("invalid_matcher"));

        // A matcher with an empty name is refused naming it, and an invalid
        // regex is refused naming the matcher.
        assert!(Matcher::new("", MatchOp::Eq, "v").is_err());
        let bad = Matcher::new("host", MatchOp::Regex, "(").unwrap_err();
        assert!(matches!(
            &bad,
            TimeseriesError::InvalidMatcher { matcher, .. } if matcher.contains("host=~(")
        ));
        // `=~".*"` is a valid expression (T058) and matches anything.
        let anything = Matcher::new("host", MatchOp::Regex, ".*").unwrap();
        assert!(anything.matches_value(""));
        assert!(anything.matches_value("h1"));

        // `to < from` is refused naming the window.
        let inverted = Selector::parse(["host=h1"], 20, 10).unwrap_err();
        assert!(matches!(
            &inverted,
            TimeseriesError::UnsupportedWindow { window, .. } if window == "[20,10)"
        ));

        // The requested level is applied as the reserved-label matcher, so the
        // same `(name, op, value)` triple the index resolves is the one the
        // fallback scan evaluates.
        let selector = Selector::parse(["__name__=m"], 0, 10)
            .unwrap()
            .with_resolution("5m");
        let effective = selector.effective_matchers();
        assert_eq!(effective.len(), 2);
        assert_eq!(effective[1].name, "resolution");
        assert_eq!(effective[1].op, MatchOp::Eq);
        assert_eq!(effective[1].value, "5m");
        // A container-configured label name replaces the default.
        let custom = Selector::parse(["__name__=m"], 0, 10)
            .unwrap()
            .with_resolution_label("level")
            .with_resolution("5m");
        assert_eq!(custom.effective_matchers()[1].name, "level");

        // The timeout is required and validated; the quorum is optional.
        let required = Selector::parse(["host=h1"], 0, 10).unwrap();
        assert_eq!(required.timeout_ms, DEFAULT_TIMEOUT_MS);
        assert!(required.timeout_ms > 0);
        assert_eq!(required.quorum, None);
        assert!(required.clone().with_timeout_ms(0).is_err());
        assert!(required.clone().with_timeout_ms(-1).is_err());
        let tuned = required
            .clone()
            .with_timeout_ms(1_500)
            .unwrap()
            .with_quorum(QuorumLevel::Two);
        assert_eq!(tuned.timeout_ms, 1_500);
        assert_eq!(tuned.quorum, Some(QuorumLevel::Two));
        assert_eq!(tuned.from, 0);
        assert_eq!(tuned.to, 10);
    }
}
