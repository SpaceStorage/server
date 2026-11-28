//! `text`/BM25 query over a full-text payload index (020 T123; FR-074).
//!
//! BM25 is computed against the `fulltext_bm25` payload index: the document set
//! is the points whose field value was fed into the index (tokenised with the
//! shared [`crate::filter::tokenize`]). The lexical score is a plain positive
//! number, so it fuses with vector rank lists via [`crate::query::fusion`]
//! (two independent score domains → RRF/DBSF, both rank/score-normalising).
//!
//! Documented formula (per query term `t`, default `k1 = 1.2`, `b = 0.75`):
//!
//! ```text
//! idf(t)   = ln(1 + (N - df(t) + 0.5) / (df(t) + 0.5))
//! tf_n(t)  = tf(t,d) * (k1 + 1) / (tf(t,d) + k1 * (1 - b + b * |d| / avgdl))
//! score(d) = Σ_t idf(t) * tf_n(t)
//! ```

use crate::error::VectorError;
use crate::filter::tokenize;
use crate::model::payload::resolve_path;
use crate::query::QueryView;
use serde_json::Value;

/// The BM25 term-frequency saturation constant (FR-074).
pub const BM25_K1: f32 = 1.2;
/// The BM25 length-normalisation constant (FR-074).
pub const BM25_B: f32 = 0.75;

/// A text/BM25 query against one field (FR-074).
#[derive(Debug, Clone, PartialEq)]
pub struct TextRequest {
    pub field: String,
    pub query: String,
    pub limit: usize,
    pub with_payload: bool,
}

impl TextRequest {
    pub fn new(field: &str, query: &str, limit: usize) -> Self {
        Self {
            field: field.to_string(),
            query: query.to_string(),
            limit,
            with_payload: true,
        }
    }
}

/// The `(field, query)` text operand used by hybrid fusion (FR-072/FR-074).
#[derive(Debug, Clone, PartialEq)]
pub struct TextQuery {
    pub field: String,
    pub query: String,
}

impl TextQuery {
    pub fn new(field: &str, query: &str) -> Self {
        Self {
            field: field.to_string(),
            query: query.to_string(),
        }
    }
}

/// One text hit: its id, lexical BM25 score, and (projected) payload.
#[derive(Debug, Clone, PartialEq)]
pub struct TextHit {
    pub id: String,
    pub score: f32,
    pub payload: Option<Value>,
}

/// The tokenised documents for `field`: `(id, tokens, projection_payload)`. Only
/// points whose payload resolves `field` to a string are documents.
fn collect_docs<'a>(
    view: &'a QueryView,
    field: &str,
) -> Vec<(String, Vec<String>, Option<&'a Value>)> {
    view.points
        .iter()
        .filter_map(|point| {
            let text = point
                .payload
                .as_ref()
                .and_then(|p| resolve_path(p, field))
                .and_then(Value::as_str)?;
            Some((point.id.clone(), tokenize(text), point.payload.as_ref()))
        })
        .collect()
}

fn require_fulltext(view: &QueryView, field: &str) -> Result<(), VectorError> {
    if view.has_fulltext(field) {
        Ok(())
    } else {
        Err(VectorError::InvalidParameter {
            parameter: "field",
            detail: format!("no fulltext_bm25 payload index on field {field}"),
        })
    }
}

/// The BM25 lexical ranking for `field` over the indexed documents, most
/// relevant first, tie-broken by id, with non-matching documents omitted
/// (FR-074).
pub fn bm25_hits(
    view: &QueryView,
    field: &str,
    query: &str,
) -> Result<Vec<(String, f32)>, VectorError> {
    require_fulltext(view, field)?;
    let docs = collect_docs(view, field);
    Ok(bm25_scores(&docs, &tokenize(query))
        .into_iter()
        .map(|(id, score, _)| (id, score))
        .collect())
}

/// BM25-score `docs` against `query_tokens`; only documents with a positive
/// score are returned, most relevant first (FR-074). `docs` is
/// `(id, document_tokens, projection_payload)`.
pub fn bm25_scores(
    docs: &[(String, Vec<String>, Option<&Value>)],
    query_tokens: &[String],
) -> Vec<(String, f32, Option<Value>)> {
    let n = docs.len() as f32;
    if n == 0.0 || query_tokens.is_empty() {
        return Vec::new();
    }
    let avgdl = docs.iter().map(|(_, t, _)| t.len() as f32).sum::<f32>() / n;
    let mut scored: Vec<(String, f32, Option<Value>)> = Vec::new();
    for (id, tokens, payload) in docs {
        let dl = tokens.len() as f32;
        let mut score = 0.0f32;
        for term in query_tokens {
            let tf = tokens.iter().filter(|t| *t == term).count() as f32;
            if tf == 0.0 {
                continue;
            }
            let df = docs
                .iter()
                .filter(|(_, t, _)| t.iter().any(|x| x == term))
                .count() as f32;
            let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
            let denom = tf + BM25_K1 * (1.0 - BM25_B + BM25_B * dl / avgdl.max(f32::EPSILON));
            score += idf * (tf * (BM25_K1 + 1.0)) / denom;
        }
        if score > 0.0 {
            scored.push((id.clone(), score, payload.cloned()));
        }
    }
    scored.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    scored
}

/// Run a `text`/BM25 query (FR-074). Refuses a field without a `fulltext_bm25`
/// index, naming the field.
pub fn text_search(view: &QueryView, req: &TextRequest) -> Result<Vec<TextHit>, VectorError> {
    require_fulltext(view, &req.field)?;
    let docs = collect_docs(view, &req.field);
    Ok(bm25_scores(&docs, &tokenize(&req.query))
        .into_iter()
        .take(req.limit.max(1))
        .map(|(id, score, payload)| TextHit {
            id,
            score,
            payload: if req.with_payload { payload } else { None },
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::point::Point;
    use crate::query::QueryView;
    use std::collections::{BTreeMap, BTreeSet};

    fn view(docs: &[(&str, &str)]) -> QueryView {
        let mut points = Vec::new();
        for (id, text) in docs {
            let mut p = Point::new(*id);
            p.vectors.insert("v".into(), vec![1.0, 0.0]);
            p.payload = Some(serde_json::json!({ "body": text }));
            points.push(p);
        }
        let mut fulltext = BTreeSet::new();
        fulltext.insert("body".to_string());
        QueryView {
            points,
            metrics: BTreeMap::new(),
            fulltext_fields: fulltext,
        }
    }

    /// T123 (FR-074): BM25 ranks a rare-term match first and omits non-matches.
    #[test]
    fn bm25_ranks_by_relevance_and_omits_non_matches() {
        let v = view(&[
            ("d1", "quick brown fox"),
            ("d2", "quick brown"),
            ("d3", "lazy dog"),
        ]);
        let hits = bm25_hits(&v, "body", "quick fox").unwrap();
        let ids: Vec<&str> = hits.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, vec!["d1", "d2"]);
        assert!(hits[0].1 > hits[1].1 && hits[1].1 > 0.0);
    }

    /// T123 (FR-074): a field without a fulltext_bm25 index is refused by name.
    #[test]
    fn a_field_without_an_index_is_refused() {
        let v = view(&[("d1", "quick")]);
        let err = bm25_hits(&v, "missing", "quick").unwrap_err();
        assert!(err.to_string().contains("missing"), "{err}");
    }
}
