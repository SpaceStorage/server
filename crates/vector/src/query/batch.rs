//! Batch Query API composition (020 T124; FR-075/FR-076).
//!
//! A *query* batch composes several query operations with **per-operation
//! outcomes**; one failing or unexpressible operation never aborts the rest.
//! An operation that cannot be expressed on the wire returns an explicit
//! not-supported answer naming the element (FR-076) — it never silently
//! degrades to another operation.

use crate::error::VectorError;
use crate::query::mmr::{mmr, MmrRequest};
use crate::query::nearest::ScoredPoint;
use crate::query::text::{text_search, TextHit, TextRequest};
use crate::query::QueryView;

/// One operation of a query batch (FR-075).
#[derive(Debug, Clone, PartialEq)]
pub enum QueryOp {
    /// A `text`/BM25 query (FR-074).
    Text(TextRequest),
    /// An `mmr` query (FR-073).
    Mmr(MmrRequest),
    /// An operation with no wire form: refused naming the element (FR-076).
    Unsupported { element: String, detail: String },
}

impl QueryOp {
    /// The operation kind reported in the outcome.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Text(_) => "text",
            Self::Mmr(_) => "mmr",
            Self::Unsupported { .. } => "unsupported",
        }
    }
}

/// The value produced by one successful query operation (FR-075).
#[derive(Debug, Clone, PartialEq)]
pub enum QueryValue {
    /// The hits of a text/BM25 query.
    Text(Vec<TextHit>),
    /// The scored points of a scored query (e.g. `mmr`).
    Scored(Vec<ScoredPoint>),
}

/// The outcome of one operation of a query batch (FR-075).
#[derive(Debug, Clone, PartialEq)]
pub struct QueryOpOutcome {
    pub index: usize,
    pub kind: String,
    pub ok: bool,
    pub value: Option<QueryValue>,
    pub error: Option<String>,
}

/// The outcome of a query batch: every operation's outcome plus the counts
/// (FR-075).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct QueryBatchOutcome {
    pub operations: Vec<QueryOpOutcome>,
    pub succeeded: usize,
    pub failed: usize,
}

/// Run a query batch (FR-075). Each operation is executed independently; a
/// failure (or an unexpressible operation naming its element) is recorded per
/// operation, never aborting the batch (FR-076).
pub fn query_batch(view: &QueryView, ops: &[QueryOp]) -> QueryBatchOutcome {
    let mut outcome = QueryBatchOutcome::default();
    for (index, op) in ops.iter().enumerate() {
        let kind = op.kind().to_string();
        let result: Result<QueryValue, String> = match op {
            QueryOp::Text(req) => text_search(view, req)
                .map(QueryValue::Text)
                .map_err(|e| e.to_string()),
            QueryOp::Mmr(req) => mmr(view, req)
                .map(QueryValue::Scored)
                .map_err(|e| e.to_string()),
            QueryOp::Unsupported { element, detail } => Err(format!(
                "{} ({detail})",
                VectorError::UnknownOperation {
                    type_name: "query".to_string(),
                    op: element.clone(),
                }
            )),
        };
        match result {
            Ok(value) => {
                outcome.succeeded += 1;
                outcome.operations.push(QueryOpOutcome {
                    index,
                    kind,
                    ok: true,
                    value: Some(value),
                    error: None,
                });
            }
            Err(error) => {
                outcome.failed += 1;
                outcome.operations.push(QueryOpOutcome {
                    index,
                    kind,
                    ok: false,
                    value: None,
                    error: Some(error),
                });
            }
        }
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::QueryView;
    use spacestorage_types::VectorMetric;
    use std::collections::{BTreeMap, BTreeSet};

    /// T124 (FR-075/FR-076): a failing/unexpressible op does not abort the rest.
    #[test]
    fn a_failing_operation_does_not_abort_the_batch() {
        let mut metrics = BTreeMap::new();
        metrics.insert("v".to_string(), VectorMetric::Cosine);
        let mut fulltext = BTreeSet::new();
        fulltext.insert("body".to_string());
        let mut point = crate::model::point::Point::new("a");
        point.vectors.insert("v".into(), vec![1.0, 0.0]);
        point.payload = Some(serde_json::json!({ "body": "quick brown" }));
        let view = QueryView {
            points: vec![point],
            metrics,
            fulltext_fields: fulltext,
        };
        let ops = vec![
            QueryOp::Mmr(MmrRequest::new("v", vec![1.0, 0.0], 1.0, 1)),
            QueryOp::Unsupported {
                element: "geo_shape_query".into(),
                detail: "no wire form".into(),
            },
            QueryOp::Text(TextRequest::new("missing", "quick", 1)),
        ];
        let outcome = query_batch(&view, &ops);
        assert_eq!(outcome.operations.len(), 3);
        assert!(outcome.operations[0].ok);
        assert!(!outcome.operations[1].ok);
        assert!(outcome.operations[1]
            .error
            .as_deref()
            .unwrap()
            .contains("geo_shape_query"));
        assert!(!outcome.operations[2].ok);
        assert_eq!(outcome.succeeded, 1);
        assert_eq!(outcome.failed, 2);
    }
}
