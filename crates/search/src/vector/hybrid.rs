//! k-NN composition (`T135`; `FR-OS-805`/`FR-OS-808`).
//!
//! A `_search` combines its `knn` clause(s) with the lexical `query` as one
//! `bool` disjunction: every clause is a `should`, so a document scores the
//! **sum** of the clauses it satisfies and the documented
//! `minimum_should_match = 1` applies when no `must`/`filter` is present. That
//! is the same arithmetic the executor already applies to `bool` — this module
//! adds no second scorer.
//!
//! A pure top-level `knn` request must not inherit the default `match_all`
//! lexical clause (that would add `+1` to every hit), so the lexical side is
//! included only when the body actually declared `query`:
//! [`SearchRequest::query_explicit`].

use crate::error::SearchError;
use crate::mapping::IndexMapping;
use crate::query::ast::{QueryNode, SearchRequest};

use super::query::KnnClause;

/// Build the executable tree: `knn` clause(s) plus the optional lexical query.
pub fn combine(
    request: &SearchRequest,
    lexical: QueryNode,
    mapping: &IndexMapping,
) -> Result<QueryNode, SearchError> {
    let mut should = Vec::with_capacity(request.knn.len() + 1);
    for clause in &request.knn {
        let mut clause = clause.clone();
        if let Some(filter) = clause.filter.take() {
            clause.filter = Some(filter.lower_strings(mapping)?);
        }
        should.push(QueryNode::Knn {
            clause: Box::new(clause),
        });
    }
    if request.query_explicit {
        should.push(lexical);
    }
    Ok(QueryNode::Bool {
        must: Vec::new(),
        filter: Vec::new(),
        should,
        must_not: Vec::new(),
        minimum_should_match: None,
        boost: 1.0,
    })
}

/// The default response size of a pure-k-NN request: the largest `k`.
pub fn knn_size(clauses: &[KnnClause]) -> u32 {
    clauses.iter().map(|clause| clause.k).max().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn request(knn: Value, explicit_query: bool) -> SearchRequest {
        let body = if explicit_query {
            json!({"knn": knn, "query": {"term": {"kind": "a"}}})
        } else {
            json!({"knn": knn})
        };
        crate::query::parse_search_request("", &body).expect("parses")
    }

    fn small_mapping() -> IndexMapping {
        IndexMapping::empty()
    }

    #[test]
    fn pure_knn_does_not_add_the_default_match_all_score() {
        let request = request(
            json!({"field": "embedding", "vector": [1.0, 0.0], "k": 3}),
            false,
        );
        let tree = combine(&request, QueryNode::match_all(), &small_mapping()).unwrap();
        let QueryNode::Bool { should, must, .. } = &tree else {
            panic!("knn combines into bool: {tree:?}");
        };
        assert!(must.is_empty());
        assert_eq!(should.len(), 1);
        assert!(matches!(should[0], QueryNode::Knn { .. }));
    }

    #[test]
    fn an_explicit_query_is_a_sibling_should_clause() {
        let request = request(
            json!({"field": "embedding", "vector": [1.0, 0.0], "k": 3}),
            true,
        );
        let tree = combine(&request, QueryNode::match_all(), &small_mapping()).unwrap();
        let QueryNode::Bool { should, .. } = &tree else {
            panic!("knn combines into bool");
        };
        assert_eq!(should.len(), 2);
        assert!(matches!(should[1], QueryNode::MatchAll { .. }));
    }

    #[test]
    fn the_default_size_is_the_largest_k() {
        let request = request(
            json!([
                {"field": "embedding", "vector": [1.0, 0.0], "k": 2},
                {"field": "embedding", "vector": [0.0, 1.0], "k": 7}
            ]),
            false,
        );
        assert_eq!(knn_size(&request.knn), 7);
        assert_eq!(request.knn.len(), 2);
    }
}
