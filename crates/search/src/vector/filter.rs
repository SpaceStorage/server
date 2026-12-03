//! Pre-filter translation (`T133`; `FR-OS-806`/`FR-OS-812`).
//!
//! A `knn` clause may carry a query-DSL `filter`. The clause is executed by the
//! **same** executor as the lexical query over the **same** pinned generation,
//! so the document set is exactly what a `{"bool":{"filter":…}}` search would
//! select. That set is then handed to the native engine as a `has_id` filter
//! with `exact = true`: the candidate list is the filtered set, never an ANN
//! approximation of it, which is what makes the filtered answer exact.
//!
//! The native engine compares point ids, and a projection point id is the
//! document `_id`, so the caller only has to map `DocRef` back to its id (see
//! [`super::index::DocIndex`]).

use spacestorage_vector::filter::{Filter, FilterLeaf};

use crate::error::SearchError;
use crate::query::exec::{DocRef, ExecContext};

/// The documents the `filter` clause selects in the pinned generation.
pub fn matching_docs(
    context: &ExecContext<'_>,
    filter: &crate::query::QueryNode,
) -> Result<Vec<DocRef>, SearchError> {
    Ok(context
        .execute(filter)?
        .into_iter()
        .map(|matched| matched.doc_ref)
        .collect())
}

/// The native `has_id` filter over the pre-filtered document ids.
///
/// An empty id list is a legal filter that matches nothing; it is **not**
/// replaced by "no filter", because that would widen the answer.
pub fn native_filter(ids: Vec<String>) -> Filter {
    Filter::leaf(FilterLeaf::has_id(ids))
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_vector::filter::EvalCtx;
    use spacestorage_vector::model::point::Point;

    #[test]
    fn native_filter_matches_exactly_the_named_ids() {
        let filter = native_filter(vec!["a".into(), "c".into()]);
        let matches = |id: &str| filter.matches(&EvalCtx::for_point(&Point::new(id)));
        assert!(matches("a"));
        assert!(!matches("b"));
        assert!(matches("c"));
    }

    #[test]
    fn an_empty_pre_filter_matches_nothing() {
        let filter = native_filter(Vec::new());
        assert!(!filter.matches(&EvalCtx::for_point(&Point::new("a"))));
        assert!(!filter.is_empty(), "an empty id list is still a filter");
    }
}
