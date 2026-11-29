//! Merged label-index view over parts plus the MemTable (021 FR-032).
//!
//! A query never asks one part at a time: the answer must be "the series in this
//! container", not "the series in this part". [`MergedIndex`] is therefore built
//! once per query from the current part indexes **and** the MemTable's index,
//! and the plan is pinned to that snapshot — a concurrent flush or append cannot
//! widen or narrow the answer halfway through (`021` T073; R17).
//!
//! Series ids are container-wide (the frozen `021` FR-020 hash), so the same
//! series appearing in a part and in the MemTable is one series, and a divergent
//! label set is a named collision, never a merge (`021` R8).

use std::borrow::Borrow;

use crate::error::TimeseriesError;
use crate::index::matcher::{MatcherPlan, resolve};
use crate::index::postings::LabelIndex;
use crate::model::selector::Matcher;

/// One pinned, query-wide union of every index source.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MergedIndex {
    index: LabelIndex,
    sources: usize,
}

impl MergedIndex {
    /// Merge the given index sources into one pinned view.
    pub fn new<S>(sources: impl IntoIterator<Item = S>) -> Result<Self, TimeseriesError>
    where
        S: Borrow<LabelIndex>,
    {
        let mut index = LabelIndex::new();
        let mut count = 0usize;
        for source in sources {
            index.merge(source.borrow())?;
            count += 1;
        }
        Ok(Self {
            index,
            sources: count,
        })
    }

    /// Alias for [`Self::new`] that reads as "the parts I read".
    pub fn from_parts<S>(parts: impl IntoIterator<Item = S>) -> Result<Self, TimeseriesError>
    where
        S: Borrow<LabelIndex>,
    {
        Self::new(parts)
    }

    /// The merged index itself (postings and forward dictionary).
    pub fn index(&self) -> &LabelIndex {
        &self.index
    }

    /// How many index sources (parts and the MemTable) went into the view.
    pub fn sources(&self) -> usize {
        self.sources
    }

    /// Series in the view.
    pub fn len(&self) -> usize {
        self.index.len()
    }

    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    /// The label set of one series in the view.
    pub fn labels(&self, series_id: u64) -> Option<&crate::model::series::Labels> {
        self.index.labels(series_id)
    }

    /// Compile a matcher list against the pinned view (`021` T074).
    pub fn resolve(&self, matchers: &[Matcher]) -> MatcherPlan {
        resolve(&self.index, matchers)
    }

    /// Compile a selector's effective matchers against the pinned view.
    pub fn resolve_selector(&self, selector: &crate::model::selector::Selector) -> MatcherPlan {
        self.resolve(&selector.effective_matchers())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::matcher;
    use crate::index::postings::LabelIndex;
    use crate::model::selector::{Matcher, Selector};
    use crate::model::series::Labels;

    fn labels(pairs: &[(&str, &str)]) -> Labels {
        Labels::new(
            pairs
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).to_string())),
        )
        .unwrap()
    }

    fn part(series: &[Labels]) -> LabelIndex {
        LabelIndex::insert_all(
            series
                .iter()
                .map(|set| (crate::series_id::series_id(set), set.clone())),
        )
        .unwrap()
    }

    /// T073 (FR-032; R17): the union view over every part index **plus** the
    /// MemTable index, pinned per query, resolving across sources and refusing a
    /// cross-source collision.
    #[test]
    fn t073_the_merged_view_is_pinned_and_resolves_across_sources() {
        let a = labels(&[("__name__", "m"), ("job", "api"), ("host", "h1")]);
        let b = labels(&[("__name__", "m"), ("job", "api"), ("host", "h2")]);
        let c = labels(&[("__name__", "n"), ("job", "db")]);
        let d = labels(&[("__name__", "m"), ("host", "h3")]);
        let e = labels(&[("__name__", "m"), ("job", "web")]);
        let (id_a, id_b, id_c, id_d, id_e) = (
            crate::series_id::series_id(&a),
            crate::series_id::series_id(&b),
            crate::series_id::series_id(&c),
            crate::series_id::series_id(&d),
            crate::series_id::series_id(&e),
        );

        // Two parts and the MemTable's index — three sources, five series.
        let first = part(&[a.clone(), b.clone()]);
        let second = part(&[c.clone(), d.clone()]);
        let buffered = part(&[e.clone()]);
        assert_eq!(first.len(), 2);
        assert_eq!(second.len(), 2);

        let merged = MergedIndex::from_parts([&first, &second, &buffered]).unwrap();
        assert_eq!(merged.sources(), 3);
        assert_eq!(merged.len(), 5);
        assert_eq!(merged.labels(id_d), Some(&d));

        // A matcher resolves across parts, not per part.
        let mut ids = merged.resolve(&[Matcher::parse("__name__=m").unwrap()]).ids;
        ids.sort_unstable();
        let mut expected = vec![id_a, id_b, id_d, id_e];
        expected.sort_unstable();
        assert_eq!(ids, expected);

        // `!=` complements against the *merged* universe and still sees the
        // series that carry no `host` at all (`c`).
        let plan = merged.resolve(&[
            Matcher::parse("__name__=m").unwrap(),
            Matcher::parse("host!=h1").unwrap(),
        ]);
        assert!(plan.index_used);
        assert_eq!(plan.universe, 5);
        let mut ids = plan.ids;
        ids.sort_unstable();
        let mut expected = vec![id_b, id_d, id_e];
        expected.sort_unstable();
        assert_eq!(ids, expected);
        assert!(!ids.contains(&id_c), "c is __name__=n and was excluded");

        // A selector's reserved level matcher resolves through the merged view.
        let rolled = labels(&[("__name__", "m"), ("host", "h1"), ("resolution", "5m")]);
        let mut with_rollup = part(&[rolled.clone()]);
        with_rollup
            .insert(crate::series_id::series_id(&rolled), &rolled)
            .unwrap();
        let view = MergedIndex::new([&first, &with_rollup]).unwrap();
        let selector = Selector::parse(["__name__=m"], 0, 10)
            .unwrap()
            .with_resolution("5m");
        let plan = view.resolve_selector(&selector);
        assert!(plan.index_used);
        assert_eq!(plan.ids, vec![crate::series_id::series_id(&rolled)]);

        // Pinned: the view is a snapshot, so later writes to a source do not
        // leak into the plan a query already holds.
        let mut growing = part(&[a.clone()]);
        let pinned = MergedIndex::new([&growing]).unwrap();
        assert_eq!(pinned.len(), 1);
        growing.insert(id_e, &e).unwrap();
        assert_eq!(growing.len(), 2);
        assert_eq!(pinned.len(), 1, "the pinned view must not see later writes");
        assert!(pinned.labels(id_e).is_none());

        // The same series twice is one series; a divergent label set is refused.
        let same = MergedIndex::new([&first, &part(&[a.clone()])]).unwrap();
        assert_eq!(same.len(), 2);
        let forged = LabelIndex::insert_all([(id_a, labels(&[("__name__", "forged")]))]).unwrap();
        let collision = MergedIndex::new([&first, &forged]).unwrap_err();
        assert!(matches!(
            collision,
            TimeseriesError::SeriesIdCollision { series_id } if series_id == id_a
        ));

        // Uniform answers: resolving over the merged view equals resolving over
        // a single index built from every series, for every operator shape.
        let all = part(&[a, b, c, d, e]);
        for text in [
            "job=api",
            "job!=api",
            "host=~h[12]",
            "host!~h[12]",
            "job=",
            "__name__=m",
        ] {
            let matcher = Matcher::parse(text).unwrap();
            let merged_plan = merged.resolve(std::slice::from_ref(&matcher));
            let single_plan = matcher::resolve(&all, std::slice::from_ref(&matcher));
            assert_eq!(merged_plan.ids, single_plan.ids, "{text}");
            assert_eq!(merged_plan.index_used, single_plan.index_used, "{text}");
        }
    }
}
