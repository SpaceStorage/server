//! Series identity: canonical labels, Prometheus name validation and the frozen
//! hash input (`021` FR-020/FR-025; data-model §3; R8).
//!
//! A label set is stored **sorted by name**, so two requests that name the same
//! labels in a different order produce byte-identical canonical bytes and
//! therefore the same series id. The canonical byte encoding is
//! `name \x00 value \xff` repeated — the exact input to the workspace's frozen
//! [`spacestorage_types::hll_hash64`] (`021` R8). Nothing else may encode a
//! series id.

use std::collections::BTreeMap;

use crate::error::TimeseriesError;

/// The label that carries the metric name (Prometheus `__name__`).
pub const METRIC_NAME_LABEL: &str = "__name__";

/// A metric or label name is valid when it matches the Prometheus grammar.
///
/// Metric names: `[a-zA-Z_:][a-zA-Z0-9_:]*`; label names:
/// `[a-zA-Z_][a-zA-Z0-9_]*` (a label name may not contain `:`).
fn name_is_valid(name: &str, allow_colon: bool) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        Some(':') if allow_colon => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || (allow_colon && c == ':'))
}

/// Validate a metric name (`__name__`), naming the offending element (`021`
/// FR-025).
pub fn validate_metric_name(name: &str) -> Result<(), TimeseriesError> {
    if name_is_valid(name, true) {
        Ok(())
    } else {
        Err(TimeseriesError::InvalidName {
            element: "metric_name".into(),
            name: name.to_string(),
            reason: "must match [a-zA-Z_:][a-zA-Z0-9_:]*".into(),
        })
    }
}

/// Validate a label name, naming the offending element (`021` FR-025).
pub fn validate_label_name(name: &str) -> Result<(), TimeseriesError> {
    if name_is_valid(name, false) {
        Ok(())
    } else {
        Err(TimeseriesError::InvalidName {
            element: "label".into(),
            name: name.to_string(),
            reason: "must match [a-zA-Z_][a-zA-Z0-9_]*".into(),
        })
    }
}

/// A validated, canonically ordered label set (`021` data-model §3).
///
/// Construction is the only way in, so an instance always has unique names,
/// valid Prometheus names and ascending name order.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Labels {
    entries: Vec<(String, String)>,
}

impl Labels {
    /// Validate, sort by name and deduplicate-check a label set.
    ///
    /// A duplicate label name is refused naming it (`021` FR-025); an invalid
    /// metric or label name is refused naming the element.
    pub fn new(
        entries: impl IntoIterator<Item = (String, String)>,
    ) -> Result<Self, TimeseriesError> {
        let mut collected: Vec<(String, String)> = entries.into_iter().collect();
        for (name, value) in &collected {
            if name == METRIC_NAME_LABEL {
                // The metric name is the *value* of `__name__`, not the label key.
                validate_metric_name(value)?;
            } else {
                validate_label_name(name)?;
            }
        }
        collected.sort_by(|a, b| a.0.cmp(&b.0));
        for pair in collected.windows(2) {
            if pair[0].0 == pair[1].0 {
                return Err(TimeseriesError::InvalidName {
                    element: "label".into(),
                    name: pair[0].0.clone(),
                    reason: "duplicate label name".into(),
                });
            }
        }
        Ok(Self { entries: collected })
    }

    /// Build from a `BTreeMap` (already unique and ordered).
    pub fn from_map(map: &BTreeMap<String, String>) -> Result<Self, TimeseriesError> {
        Self::new(map.iter().map(|(k, v)| (k.clone(), v.clone())))
    }

    /// The `__name__` value, when present.
    pub fn metric_name(&self) -> Option<&str> {
        self.get(METRIC_NAME_LABEL)
    }

    /// One label value.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.entries
            .binary_search_by(|(key, _)| key.as_str().cmp(name))
            .ok()
            .map(|at| self.entries[at].1.as_str())
    }

    /// Whether a label name is present (regardless of value).
    pub fn contains(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    /// Iterate `(name, value)` in canonical (name) order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entries.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The exact hash input: `name \x00 value \xff`, repeated in name order.
    ///
    /// The separator pair is injective, so `a=b, c=d` cannot collide with
    /// `a=b\x00c=d` (`021` R8).
    pub fn canonical_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for (name, value) in &self.entries {
            out.extend_from_slice(name.as_bytes());
            out.push(0);
            out.extend_from_slice(value.as_bytes());
            out.push(0xff);
        }
        out
    }

    /// The canonical bytes as an injective Latin-1 string: every byte maps to the
    /// `char` of the same code point, so the key sorts and compares exactly like
    /// the bytes (the raw `\xff` separator byte is not valid UTF-8).
    pub fn canonical_key(&self) -> String {
        self.canonical_bytes().into_iter().map(char::from).collect()
    }

    /// A plain map view (used by the description and by tests).
    pub fn to_map(&self) -> BTreeMap<String, String> {
        self.entries.iter().cloned().collect()
    }

    /// A copy with one label set (or replaced) — the rollup path's way of adding
    /// the reserved `resolution` label, and `count_values`' way of naming the
    /// counted value (`021` FR-118).
    pub fn with_label(
        &self,
        name: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<Self, TimeseriesError> {
        let name = name.into();
        let value = value.into();
        let mut entries: Vec<(String, String)> = self
            .entries
            .iter()
            .filter(|(key, _)| key != &name)
            .cloned()
            .collect();
        entries.push((name, value));
        Self::new(entries)
    }

    /// A copy with `__name__` replaced (`021` downsample output identity).
    pub fn with_metric_name(&self, name: impl Into<String>) -> Result<Self, TimeseriesError> {
        self.with_label(METRIC_NAME_LABEL, name)
    }
}

impl std::fmt::Display for Labels {
    /// Prometheus-style rendering, used in refusal messages.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = self.metric_name().unwrap_or("");
        write!(f, "{name}{{")?;
        let mut first = true;
        for (key, value) in self.iter() {
            if key == METRIC_NAME_LABEL {
                continue;
            }
            if !first {
                write!(f, ",")?;
            }
            first = false;
            write!(f, "{key}=\"{value}\"")?;
        }
        write!(f, "}}")
    }
}

/// A stored series: the frozen id plus its label set and creation instant
/// (`021` data-model §3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Series {
    pub series_id: u64,
    pub labels: Labels,
    pub created_at: i64,
}

impl Series {
    /// Build a series, hashing its canonical label bytes (`021` FR-020).
    pub fn new(labels: Labels, created_at: i64) -> Self {
        let series_id = crate::series_id::series_id(&labels);
        Self {
            series_id,
            labels,
            created_at,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(pairs: &[(&str, &str)]) -> Result<Labels, TimeseriesError> {
        Labels::new(
            pairs
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).to_string())),
        )
    }

    #[test]
    fn labels_are_canonically_ordered_by_name() {
        let set = labels(&[
            ("zone", "a"),
            ("__name__", "http_requests_total"),
            ("host", "h1"),
        ])
        .unwrap();
        let names: Vec<&str> = set.iter().map(|(name, _)| name).collect();
        assert_eq!(names, vec!["__name__", "host", "zone"]);
        assert_eq!(set.metric_name(), Some("http_requests_total"));
        assert_eq!(set.get("host"), Some("h1"));
        assert_eq!(set.get("missing"), None);
        assert!(set.contains("zone"));
        assert!(!set.contains("nope"));
    }

    #[test]
    fn the_hash_input_is_exactly_name_nul_value_ff() {
        let set = labels(&[("__name__", "m"), ("a", "b")]).unwrap();
        assert_eq!(
            set.canonical_bytes(),
            b"__name__\x00m\xffa\x00b\xff".to_vec()
        );
        // The separator pair is injective: two different sets cannot collide.
        let other = labels(&[("__name__", "m"), ("a\x00b", "c")]);
        assert!(other.is_err(), "a NUL inside a name is not a valid label");
    }

    #[test]
    fn series_id_is_stable_across_request_label_order() {
        let first = Series::new(
            labels(&[
                ("__name__", "http_requests_total"),
                ("job", "api"),
                ("host", "h1"),
            ])
            .unwrap(),
            10,
        );
        let second = Series::new(
            labels(&[
                ("host", "h1"),
                ("__name__", "http_requests_total"),
                ("job", "api"),
            ])
            .unwrap(),
            99,
        );
        assert_eq!(first.series_id, second.series_id);
        // Different labels are a different series.
        let third = Series::new(
            labels(&[("__name__", "http_requests_total"), ("job", "api")]).unwrap(),
            10,
        );
        assert_ne!(first.series_id, third.series_id);
    }

    #[test]
    fn a_duplicate_label_name_is_refused_naming_it() {
        let error = labels(&[("job", "a"), ("job", "b")]).unwrap_err();
        assert!(matches!(
            &error,
            TimeseriesError::InvalidName { element, name, .. }
                if element == "label" && name == "job"
        ));
        assert!(error.to_string().contains("duplicate label name"));
    }

    #[test]
    fn invalid_metric_and_label_names_are_refused_naming_the_element() {
        let bad_metric = labels(&[("__name__", "9lives")]).unwrap_err();
        assert!(
            matches!(&bad_metric, TimeseriesError::InvalidName { element, .. } if element == "metric_name")
        );
        assert!(bad_metric.to_string().contains("9lives"));

        let bad_label = labels(&[("host-name", "h1")]).unwrap_err();
        assert!(
            matches!(&bad_label, TimeseriesError::InvalidName { element, .. } if element == "label")
        );
        assert!(bad_label.to_string().contains("host-name"));

        // A metric name may contain `:`; a label name may not.
        assert!(labels(&[("__name__", "job:rate5m")]).is_ok());
        assert!(labels(&[("job:rate", "x")]).is_err());
        // `__name__` itself is the one double-underscore label we accept.
        assert!(labels(&[("__name__", "m")]).is_ok());
    }
}
