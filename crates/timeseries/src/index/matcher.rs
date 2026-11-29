//! Matcher to bitmap expression compilation and `index_used` (021 FR-024/FR-032).
//!
//! The index answers a selector with roaring-bitmap algebra, never with a
//! per-series predicate loop:
//!
//! - `=` intersects the `(label, value)` posting;
//! - `=~` unions the postings of every label value the anchored expression
//!   accepts;
//! - `!=` and `!~` are the complement of those sets **against the universe of
//!   series the other matchers left standing**, which is exactly what makes a
//!   series that does not carry the label satisfy `label!="v"` (a missing label
//!   is the empty string, as in Prometheus);
//! - a label with no postings at all cannot be answered from the index, so the
//!   plan falls back to a scan and reports `index_used = false` rather than
//!   pretending otherwise.
//!
//! Regexes are evaluated by [`Matcher::matches_value`] only, so the index and the
//! fallback scan can never disagree about `^(?:expr)$` (`021` R7).

use roaring::RoaringBitmap;

use crate::index::postings::LabelIndex;
use crate::model::selector::{MatchOp, Matcher};

/// The plan a selector became (`021` FR-024/FR-032).
///
/// `ids` are ascending series ids, `index_used` says whether every matcher was
/// answered from postings, and `fallbacks` names the labels that forced a scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatcherPlan {
    /// Series ids the selector selects, ascending.
    pub ids: Vec<u64>,
    /// Whether every matcher was resolved from postings.
    pub index_used: bool,
    /// Label names with no postings that forced the scan, in matcher order.
    pub fallbacks: Vec<String>,
    /// How many series the plan considered.
    pub universe: usize,
}

impl MatcherPlan {
    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    pub fn len(&self) -> usize {
        self.ids.len()
    }

    pub fn contains(&self, series_id: u64) -> bool {
        self.ids.binary_search(&series_id).is_ok()
    }
}

/// Compile a matcher list into one plan against the pinned index (`021` T074).
pub fn resolve(index: &LabelIndex, matchers: &[Matcher]) -> MatcherPlan {
    let mut fallbacks: Vec<String> = Vec::new();
    // Positive matchers narrow the candidate set by intersection…
    let mut positives: Option<RoaringBitmap> = None;
    // …and negative ones subtract from it afterwards, which is the complement
    // against the universe the other matchers produced.
    let mut negatives: Vec<RoaringBitmap> = Vec::new();

    for matcher in matchers {
        if !index.has_label(&matcher.name) {
            // Nothing was indexed under this label in this part set: no posting
            // can prove absence, so the matcher must see the label set itself.
            if !fallbacks.contains(&matcher.name) {
                fallbacks.push(matcher.name.clone());
            }
            continue;
        }
        match matcher.op {
            MatchOp::Eq => intersect(&mut positives, equality_bitmap(index, matcher)),
            MatchOp::Regex => intersect(&mut positives, regex_bitmap(index, matcher)),
            MatchOp::NotEq => negatives.push(equality_bitmap(index, matcher)),
            MatchOp::NotRegex => negatives.push(regex_bitmap(index, matcher)),
        }
    }

    if !fallbacks.is_empty() {
        // The honest answer: the predicate is evaluated per series, and the
        // caller is told the index did not answer this selector.
        let ids = index
            .series()
            .filter(|(_, labels)| matchers.iter().all(|matcher| matcher.matches(labels)))
            .map(|(series_id, _)| series_id)
            .collect();
        return MatcherPlan {
            ids,
            index_used: false,
            fallbacks,
            universe: index.len(),
        };
    }

    let mut selected = positives.unwrap_or_else(|| index.universe_bitmap());
    for excluded in negatives {
        selected -= &excluded;
    }
    let ids = selected
        .iter()
        .filter_map(|ordinal| index.id_of(ordinal))
        .collect();
    MatcherPlan {
        ids,
        index_used: true,
        fallbacks,
        universe: index.len(),
    }
}

/// `label="value"`: the posting itself, or — for the empty value — every series
/// that does **not** carry the label, because a missing label reads as `""`.
fn equality_bitmap(index: &LabelIndex, matcher: &Matcher) -> RoaringBitmap {
    if matcher.value.is_empty() {
        let mut set = index.universe_bitmap();
        set -= &index.with_label_bitmap(&matcher.name);
        return set;
    }
    index
        .bitmap(&matcher.name, &matcher.value)
        .cloned()
        .unwrap_or_default()
}

/// `label=~"expr"`: the union of every posting whose value the anchored
/// expression accepts, plus the label-less series when `expr` also accepts `""`.
///
/// A `!~` matcher resolves to the same *positive* expression set; the caller
/// subtracts it. [`Matcher::matches_value`] negates for `!~`, so the accept
/// predicate is inverted here rather than compiling a second regex.
fn regex_bitmap(index: &LabelIndex, matcher: &Matcher) -> RoaringBitmap {
    let accepts = |value: &str| match matcher.op {
        MatchOp::NotRegex => !matcher.matches_value(value),
        _ => matcher.matches_value(value),
    };
    let mut set = RoaringBitmap::new();
    if let Some(values) = index.value_bitmaps(&matcher.name) {
        for (value, bitmap) in values {
            if accepts(value) {
                set |= bitmap;
            }
        }
    }
    if accepts("") {
        let mut absent = index.universe_bitmap();
        absent -= &index.with_label_bitmap(&matcher.name);
        set |= absent;
    }
    set
}

fn intersect(acc: &mut Option<RoaringBitmap>, set: RoaringBitmap) {
    match acc {
        Some(current) => *current &= set,
        None => *acc = Some(set),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::TimeseriesError;
    use crate::model::selector::{MatchOp, Matcher};
    use crate::model::series::Labels;

    fn labels(pairs: &[(&str, &str)]) -> Labels {
        Labels::new(
            pairs
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).to_string())),
        )
        .unwrap()
    }

    /// Four series; `d` deliberately carries no `job` label, and `c` no `host`.
    fn part() -> Vec<(u64, Labels)> {
        [
            labels(&[("__name__", "m"), ("job", "api"), ("host", "h1")]),
            labels(&[("__name__", "m"), ("job", "api"), ("host", "h2")]),
            labels(&[("__name__", "n"), ("job", "db")]),
            labels(&[("__name__", "m"), ("host", "h3")]),
        ]
        .into_iter()
        .map(|set| (crate::series_id::series_id(&set), set))
        .collect()
    }

    /// The ids in `(a, b, c, d)` order — the order of [`part`], not of the
    /// index's ordinal order.
    fn index() -> (LabelIndex, [u64; 4]) {
        let series = part();
        let ids = [series[0].0, series[1].0, series[2].0, series[3].0];
        (LabelIndex::insert_all(series).unwrap(), ids)
    }

    fn matchers(texts: &[&str]) -> Vec<Matcher> {
        texts
            .iter()
            .map(|text| Matcher::parse(text).unwrap())
            .collect()
    }

    fn resolve_ids(index: &LabelIndex, texts: &[&str]) -> Vec<u64> {
        resolve(index, &matchers(texts)).ids
    }

    /// Assert the plan's ids equal `expected` sorted ascending.
    fn expect(index: &LabelIndex, texts: &[&str], expected: &[u64]) {
        let mut expected = expected.to_vec();
        expected.sort_unstable();
        assert_eq!(resolve_ids(index, texts), expected, "{texts:?}");
    }

    /// T058 (FR-024/FR-032; R7): bitmap algebra for all four operators, the
    /// complement-against-the-remaining-universe rule, fully anchored regexes,
    /// `=~".*"` validity, an invalid regex refused naming the matcher, and a
    /// label with no postings falling back to a scan with `index_used = false`.
    #[test]
    fn t058_bitmap_algebra_is_the_matcher_ground_truth() {
        let (index, ids) = index();
        let (a, b, c, d) = (ids[0], ids[1], ids[2], ids[3]);

        // `=` intersects the posting.
        expect(&index, &["job=api"], &[a, b]);
        expect(&index, &["__name__=m", "job=api"], &[a, b]);
        expect(&index, &["__name__=n", "job=api"], &[]);

        // `!=` is the complement against the universe of series matching the
        // other matchers: `d` has no `job` at all and is therefore `job!="api"`.
        expect(&index, &["__name__=m", "job!=api"], &[d]);
        // Without a positive matcher the universe is the whole part.
        expect(&index, &["job!=api"], &[c, d]);

        // `=~` unions every posting value the anchored expression accepts.
        expect(&index, &["host=~h[12]"], &[a, b]);
        expect(&index, &["job=~a.*|d."], &[a, b, c]);

        // `!~` is the complement of that union.
        expect(&index, &["job!~a.*"], &[c, d]);
        expect(&index, &["__name__=n", "job!~a.*"], &[c]);

        // Regexes are fully anchored: `h` is not a prefix match for `h1`.
        expect(&index, &["host=~h"], &[]);
        expect(&index, &["host!~h"], &[a, b, c, d]);
        // `=~".*"` is valid and matches everything, label-less series included.
        expect(&index, &["host=~.*"], &[a, b, c, d]);
        // The empty value is the missing label, in both directions.
        expect(&index, &["job="], &[d]);
        expect(&index, &["job!="], &[a, b, c]);

        // An invalid regex is refused naming the matcher, before any work.
        let refused = Matcher::new("host", MatchOp::Regex, "[").unwrap_err();
        assert!(matches!(
            &refused,
            TimeseriesError::InvalidMatcher { matcher, .. } if matcher == "host=~["
        ));

        // A plan that used the index says so and names no fallback.
        let plan = resolve(&index, &matchers(&["job=api"]));
        assert!(plan.index_used);
        assert!(plan.fallbacks.is_empty());
        assert_eq!(plan.universe, 4);
        assert!(plan.contains(a));
        assert!(!plan.contains(c));

        // A label no series carries cannot be answered from postings, so the
        // plan scans and reports `index_used = false` instead of an empty set.
        for text in ["zone!=x", "zone=~.*", "zone=", "zone!~z"] {
            let plan = resolve(&index, &matchers(&[text]));
            assert!(!plan.index_used, "{text} must not claim the index answered");
            assert_eq!(plan.fallbacks, vec!["zone"], "{text}");
            let mut truth: Vec<u64> = part()
                .into_iter()
                .filter(|(_, labels)| Matcher::parse(text).unwrap().matches(labels))
                .map(|(id, _)| id)
                .collect();
            truth.sort_unstable();
            assert_eq!(plan.ids, truth, "{text} must equal the scan answer");
        }
        // A resolvable matcher next to an unresolvable one is still honest.
        let mixed = resolve(&index, &matchers(&["job=api", "zone!=x"]));
        assert!(!mixed.index_used);
        assert_eq!(mixed.fallbacks, vec!["zone"]);
        expect(&index, &["job=api", "zone!=x"], &[a, b]);
    }
}
