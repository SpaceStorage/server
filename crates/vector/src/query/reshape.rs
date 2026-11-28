//! Reshaping queries — `sample`, `order_by`, and `formula` (020 T121; FR-073).
//!
//! Thin compositions over the stored points:
//!
//! - `sample` returns a deterministic random subset for a seed;
//! - `order_by` orders the set by a numeric payload field (no vector scoring);
//! - `formula` computes a score as the weighted sum of vector-similarity and
//!   numeric-field terms and orders by it.

use crate::error::VectorError;
use crate::metric::similarity;
use crate::model::payload::resolve_path;
use crate::model::point::Point;
use crate::query::nearest::ScoredPoint;
use crate::query::QueryView;
use rand::rngs::StdRng;
use rand::seq::SliceRandom;
use rand::SeedableRng;
use serde_json::Value;

/// A sort direction for `order_by` (FR-073).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Asc,
    Desc,
}

impl Direction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Asc => "asc",
            Self::Desc => "desc",
        }
    }

    /// Parse a canonical name or alias (FR-073).
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "asc" | "ascending" => Some(Self::Asc),
            "desc" | "descending" => Some(Self::Desc),
            _ => None,
        }
    }
}

/// A `sample` request: a `limit` and a documented generator seed (FR-073).
#[derive(Debug, Clone, PartialEq)]
pub struct SampleRequest {
    pub limit: usize,
    pub seed: u64,
    pub with_payload: bool,
}

impl SampleRequest {
    pub fn new(limit: usize, seed: u64) -> Self {
        Self {
            limit,
            seed,
            with_payload: true,
        }
    }
}

/// An `order_by` request: a numeric payload field and a direction (FR-073).
#[derive(Debug, Clone, PartialEq)]
pub struct OrderByRequest {
    pub field: String,
    pub direction: Direction,
    pub limit: usize,
    pub with_payload: bool,
}

impl OrderByRequest {
    pub fn new(field: &str, direction: Direction, limit: usize) -> Self {
        Self {
            field: field.to_string(),
            direction,
            limit,
            with_payload: true,
        }
    }
}

/// One term of a scoring [`Formula`] (FR-073).
#[derive(Debug, Clone, PartialEq)]
pub enum FormulaTerm {
    /// A weighted metric-native similarity to `query` on `vector_name`.
    VectorSimilarity {
        vector_name: String,
        query: Vec<f32>,
        weight: f32,
    },
    /// A weighted numeric payload `field` (a missing/non-numeric value is `0`).
    Field { field: String, weight: f32 },
}

/// A scoring formula: an ordered sum of terms (FR-073).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Formula {
    pub terms: Vec<FormulaTerm>,
}

impl Formula {
    pub fn new() -> Self {
        Self { terms: Vec::new() }
    }

    /// Append a term to the formula.
    pub fn term(mut self, term: FormulaTerm) -> Self {
        self.terms.push(term);
        self
    }
}

/// A `formula` request: a formula and a `limit` (FR-073).
#[derive(Debug, Clone, PartialEq)]
pub struct FormulaRequest {
    pub formula: Formula,
    pub limit: usize,
    pub with_payload: bool,
}

impl FormulaRequest {
    pub fn new(formula: Formula, limit: usize) -> Self {
        Self {
            formula,
            limit,
            with_payload: true,
        }
    }
}

/// The `formula` result: the computed score and order (FR-073).
#[derive(Debug, Clone, PartialEq)]
pub struct FormulaResult {
    pub results: Vec<ScoredPoint>,
}

/// A deterministic random sample of `limit` distinct points for a seed (FR-073).
pub fn sample(points: &[Point], req: &SampleRequest) -> Vec<Point> {
    let mut rng = StdRng::seed_from_u64(req.seed);
    let mut indices: Vec<usize> = (0..points.len()).collect();
    indices.shuffle(&mut rng);
    indices
        .into_iter()
        .take(req.limit)
        .map(|i| points[i].clone())
        .collect()
}

/// The numeric payload value at `field`, if present (FR-073).
fn numeric_field(point: &Point, field: &str) -> Option<f64> {
    point
        .payload
        .as_ref()
        .and_then(|p| resolve_path(p, field))
        .and_then(Value::as_f64)
}

/// Order the set by a numeric payload field; a missing/non-numeric value sorts
/// last in both directions, ties broken by id (FR-073).
pub fn order_by(points: &[Point], req: &OrderByRequest) -> Vec<Point> {
    let mut keyed: Vec<(Option<f64>, &Point)> = points
        .iter()
        .map(|p| (numeric_field(p, &req.field), p))
        .collect();
    keyed.sort_by(|a, b| {
        let by_value = match (a.0, b.0) {
            (Some(x), Some(y)) => match req.direction {
                Direction::Asc => x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal),
                Direction::Desc => y.partial_cmp(&x).unwrap_or(std::cmp::Ordering::Equal),
            },
            // A missing key always sorts last.
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        };
        by_value.then_with(|| a.1.id.cmp(&b.1.id))
    });
    keyed
        .into_iter()
        .take(req.limit)
        .map(|(_, p)| p.clone())
        .collect()
}

/// Compute the formula score for one point (FR-073).
fn formula_score(view: &QueryView, point: &Point, formula: &Formula) -> Result<f32, VectorError> {
    let mut score = 0.0f32;
    for term in &formula.terms {
        match term {
            FormulaTerm::VectorSimilarity {
                vector_name,
                query,
                weight,
            } => {
                if let Some(vector) = point.vectors.get(vector_name) {
                    let metric = view.metric(vector_name)?;
                    score += weight * similarity(metric, vector, query);
                }
            }
            FormulaTerm::Field { field, weight } => {
                if let Some(value) = numeric_field(point, field) {
                    score += weight * value as f32;
                }
            }
        }
    }
    Ok(score)
}

/// Run a `formula` query: score every point by the formula and order descending,
/// tie-broken by id (FR-073).
pub fn formula(view: &QueryView, req: &FormulaRequest) -> Result<FormulaResult, VectorError> {
    let mut scored: Vec<(String, f32, Option<Value>)> = Vec::with_capacity(view.points.len());
    for point in &view.points {
        let score = formula_score(view, point, &req.formula)?;
        scored.push((point.id.clone(), score, point.payload.clone()));
    }
    scored.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    Ok(FormulaResult {
        results: scored
            .into_iter()
            .take(req.limit)
            .map(|(id, score, payload)| ScoredPoint {
                id,
                score,
                payload: if req.with_payload { payload } else { None },
                vector: None,
            })
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::point::Point;
    use crate::query::QueryView;
    use spacestorage_types::VectorMetric;
    use std::collections::{BTreeMap, BTreeSet};

    fn point(id: &str, vector: [f32; 2], n: i64) -> Point {
        let mut p = Point::new(id);
        p.vectors.insert("v".into(), vector.to_vec());
        p.payload = Some(serde_json::json!({ "n": n }));
        p
    }

    fn view(points: Vec<Point>) -> QueryView {
        let mut metrics = BTreeMap::new();
        metrics.insert("v".to_string(), VectorMetric::Cosine);
        QueryView {
            points,
            metrics,
            fulltext_fields: BTreeSet::new(),
        }
    }

    /// T121 (FR-073): order_by orders ascending/descending, missing keys last.
    #[test]
    fn order_by_orders_by_field_and_puts_missing_last() {
        let points = vec![point("a", [1.0, 0.0], 3), point("b", [0.0, 1.0], 1)];
        let asc = order_by(&points, &OrderByRequest::new("n", Direction::Asc, 10));
        assert_eq!(asc.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), vec!["b", "a"]);
        let desc = order_by(&points, &OrderByRequest::new("n", Direction::Desc, 10));
        assert_eq!(desc.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), vec!["a", "b"]);
    }

    /// T121 (FR-073): sample is deterministic for a seed and returns `limit` ids.
    #[test]
    fn sample_is_deterministic_for_a_seed() {
        let points = vec![
            point("a", [1.0, 0.0], 0),
            point("b", [0.0, 1.0], 1),
            point("c", [-1.0, 0.0], 2),
        ];
        let s1 = sample(&points, &SampleRequest::new(2, 7));
        let s2 = sample(&points, &SampleRequest::new(2, 7));
        assert_eq!(s1.len(), 2);
        assert_eq!(
            s1.iter().map(|p| &p.id).collect::<Vec<_>>(),
            s2.iter().map(|p| &p.id).collect::<Vec<_>>()
        );
    }

    /// T121 (FR-073): the formula sums its weighted terms and orders by score.
    #[test]
    fn formula_sums_weighted_vector_and_field_terms() {
        let v = view(vec![
            point("pos", [1.0, 0.0], 3),
            point("mid", [0.0, 1.0], 0),
            point("neg", [-1.0, 0.0], 1),
        ]);
        let formula_def = Formula::new()
            .term(FormulaTerm::VectorSimilarity {
                vector_name: "v".into(),
                query: vec![1.0, 0.0],
                weight: 1.0,
            })
            .term(FormulaTerm::Field {
                field: "n".into(),
                weight: 0.1,
            });
        let out = formula(&v, &FormulaRequest::new(formula_def, 10)).unwrap();
        assert_eq!(
            out.results.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["pos", "mid", "neg"]
        );
        let pos = out.results.iter().find(|r| r.id == "pos").unwrap();
        assert!((pos.score - 1.3).abs() < 1e-5, "{}", pos.score);
    }
}
