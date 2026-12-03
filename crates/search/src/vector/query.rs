//! The `knn` clause (`T131`/`T132`; `FR-OS-803`/`FR-OS-805`/`FR-OS-815`).
//!
//! A `knn` body (or each of an array of them) is parsed into one [`KnnClause`]
//! and validated against the live mapping **by name**: a field that is not a
//! `knn_vector`, a dimension that disagrees with the declaration, or a `k`
//! outside the documented bound is refused rather than clamped.
//!
//! Execution is two-phase because the native engine is asynchronous and the
//! executor is a synchronous tree walk: [`KnnResolutions`] holds, per clause,
//! the documents the engine returned and their already-projected scores. The
//! [`crate::query::QueryNode::Knn`] leaf then only looks a document up, so the
//! tree walk stays synchronous and no lock is held across an `.await`.

use std::collections::HashMap;

use serde_json::{Map, Value};

use crate::error::SearchError;
use crate::mapping::{FieldTypeId, IndexMapping};
use crate::query::ast::pointer_for;
use crate::query::exec::DocRef;

/// The largest `k` this build accepts. One segment is addressed by `u32` doc
/// ids; `10_000` keeps the candidate set inside the documented response
/// window while still exceeding any reasonable page size.
pub const MAX_K: u32 = 10_000;

/// One parsed `knn` clause.
#[derive(Debug, Clone, PartialEq)]
pub struct KnnClause {
    /// The `knn_vector` field.
    pub field: String,
    /// The query vector; its width must equal the field's `dimension`.
    pub vector: Vec<f32>,
    /// The number of neighbours requested.
    pub k: u32,
    /// An optional query-DSL pre-filter (executed over the same generation).
    pub filter: Option<crate::query::QueryNode>,
    /// Keep only hits whose projected `_score` is at least this value.
    pub min_score: Option<f32>,
    /// Keep only hits whose native metric distance is at most this value.
    pub max_distance: Option<f32>,
    /// Multiplies the projected score (`FR-OS-807`).
    pub boost: f32,
}

impl KnnClause {
    /// Parse one clause body.
    pub fn from_json(pointer: &str, value: &Value) -> Result<Self, SearchError> {
        let object = value.as_object().ok_or_else(|| SearchError::ParsingError {
            pointer: pointer.into(),
            detail: "a knn clause must be an object".into(),
        })?;

        let field = match object.get("field") {
            Some(Value::String(field)) if !field.is_empty() => field.clone(),
            Some(Value::String(_)) => {
                return Err(SearchError::ParsingError {
                    pointer: pointer_for(pointer, "field"),
                    detail: "knn.field must not be empty".into(),
                })
            }
            Some(other) => {
                return Err(SearchError::ParsingError {
                    pointer: pointer_for(pointer, "field"),
                    detail: format!("knn.field must be a string, got {other}"),
                })
            }
            None => {
                return Err(SearchError::ParsingError {
                    pointer: pointer_for(pointer, "field"),
                    detail: "a knn clause requires [field]".into(),
                })
            }
        };

        let vector = match object.get("vector") {
            Some(Value::Array(items)) if !items.is_empty() => {
                let mut vector = Vec::with_capacity(items.len());
                for (index, item) in items.iter().enumerate() {
                    let number = item.as_f64().ok_or_else(|| SearchError::ParsingError {
                        pointer: pointer_for(&pointer_for(pointer, "vector"), &index.to_string()),
                        detail: "knn.vector components must be numbers".into(),
                    })?;
                    if !number.is_finite() {
                        return Err(SearchError::ParsingError {
                            pointer: pointer_for(
                                &pointer_for(pointer, "vector"),
                                &index.to_string(),
                            ),
                            detail: "knn.vector components must be finite".into(),
                        });
                    }
                    vector.push(number as f32);
                }
                vector
            }
            Some(Value::Array(_)) => {
                return Err(SearchError::ParsingError {
                    pointer: pointer_for(pointer, "vector"),
                    detail: "knn.vector must name at least one component".into(),
                })
            }
            Some(other) => {
                return Err(SearchError::ParsingError {
                    pointer: pointer_for(pointer, "vector"),
                    detail: format!("knn.vector must be an array of numbers, got {other}"),
                })
            }
            None => {
                return Err(SearchError::ParsingError {
                    pointer: pointer_for(pointer, "vector"),
                    detail: "a knn clause requires [vector]".into(),
                })
            }
        };

        let k = match object.get("k") {
            Some(value) => value
                .as_u64()
                .and_then(|k| u32::try_from(k).ok())
                .ok_or_else(|| SearchError::ParsingError {
                    pointer: pointer_for(pointer, "k"),
                    detail: "knn.k must be a positive integer".into(),
                })?,
            None => {
                return Err(SearchError::ParsingError {
                    pointer: pointer_for(pointer, "k"),
                    detail: "a knn clause requires [k]".into(),
                })
            }
        };

        let filter = match object.get("filter") {
            None | Some(Value::Null) => None,
            Some(value) => Some(crate::query::QueryNode::from_json(
                &pointer_for(pointer, "filter"),
                value,
            )?),
        };

        let min_score = optional_number(pointer, object, "min_score")?;
        if let Some(score) = min_score {
            if !(0.0..=1.0).contains(&score) {
                return Err(SearchError::ParsingError {
                    pointer: pointer_for(pointer, "min_score"),
                    detail: format!(
                        "knn.min_score [{score}] is outside [0, 1]; k-NN scores are projected \
                         onto that interval"
                    ),
                });
            }
        }

        // `max_distance` and OpenSearch's `radius` are the same bound; both may
        // not disagree.
        let max_distance = match (
            optional_number(pointer, object, "max_distance")?,
            optional_number(pointer, object, "radius")?,
        ) {
            (Some(distance), Some(radius)) if (distance - radius).abs() > f32::EPSILON => {
                return Err(SearchError::ParsingError {
                    pointer: pointer_for(pointer, "radius"),
                    detail: format!(
                        "knn.max_distance [{distance}] and knn.radius [{radius}] disagree; \
                         declare one bound"
                    ),
                })
            }
            (Some(distance), _) => Some(distance),
            (None, Some(radius)) => Some(radius),
            (None, None) => None,
        };
        if let Some(distance) = max_distance {
            if distance < 0.0 {
                return Err(SearchError::ParsingError {
                    pointer: pointer_for(pointer, "max_distance"),
                    detail: format!("knn.max_distance [{distance}] must not be negative"),
                });
            }
        }

        let boost = optional_number(pointer, object, "boost")?.unwrap_or(1.0);
        if !boost.is_finite() || boost <= 0.0 {
            return Err(SearchError::ParsingError {
                pointer: pointer_for(pointer, "boost"),
                detail: format!("knn.boost [{boost}] must be a positive number"),
            });
        }

        for key in object.keys() {
            if matches!(
                key.as_str(),
                "field"
                    | "vector"
                    | "k"
                    | "filter"
                    | "min_score"
                    | "max_distance"
                    | "radius"
                    | "boost"
            ) {
                continue;
            }
            return Err(SearchError::ParsingError {
                pointer: pointer_for(pointer, key),
                detail: format!("unknown knn parameter [{key}]"),
            });
        }

        Ok(Self {
            field,
            vector,
            k,
            filter,
            min_score,
            max_distance,
            boost,
        })
    }

    /// Parse a `knn` body: one object or an array of them.
    pub fn parse_list(pointer: &str, value: &Value) -> Result<Vec<Self>, SearchError> {
        match value {
            Value::Array(items) => items
                .iter()
                .enumerate()
                .map(|(index, item)| {
                    Self::from_json(&pointer_for(pointer, &index.to_string()), item)
                })
                .collect(),
            other => Ok(vec![Self::from_json(pointer, other)?]),
        }
    }

    /// Refuse the clause by name when the field, dimension or `k` is not
    /// servable. Called once the mapping is known, because the request parser
    /// has no mapping.
    pub fn validate_against(&self, mapping: &IndexMapping) -> Result<(), SearchError> {
        let Some(mapper) = mapping.get(&self.field) else {
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "query [knn] names field [{}], which is not mapped",
                    self.field
                ),
            });
        };
        if mapper.field_type != FieldTypeId::KnnVector {
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "query [knn] names field [{}] of type [{}], which is not a knn_vector field",
                    self.field,
                    mapper.field_type
                ),
            });
        }
        if let Some(spec) = &mapper.vector {
            if spec.dimension as usize != self.vector.len() {
                return Err(SearchError::IllegalArgument {
                    reason: format!(
                        "query [knn] on field [{}] has [{}] components, the field declares \
                         dimension [{}]",
                        self.field,
                        self.vector.len(),
                        spec.dimension
                    ),
                });
            }
        }
        if self.k < 1 {
            return Err(SearchError::IllegalArgument {
                reason: format!("query [knn] on field [{}] needs k >= 1", self.field),
            });
        }
        if self.k > MAX_K {
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "query [knn] on field [{}] requests k [{}], the documented bound is [{MAX_K}]",
                    self.field, self.k
                ),
            });
        }
        Ok(())
    }

    /// The DSL shape [`Self::from_json`] accepts.
    pub fn to_json(&self) -> Value {
        let mut body = Map::new();
        body.insert("field".into(), Value::String(self.field.clone()));
        body.insert(
            "vector".into(),
            Value::Array(
                self.vector
                    .iter()
                    .map(|value| {
                        serde_json::Number::from_f64(f64::from(*value))
                            .map(Value::Number)
                            .unwrap_or(Value::Null)
                    })
                    .collect(),
            ),
        );
        body.insert("k".into(), Value::from(self.k));
        if let Some(filter) = &self.filter {
            body.insert("filter".into(), filter.to_json());
        }
        if let Some(min_score) = self.min_score {
            body.insert("min_score".into(), Value::from(min_score));
        }
        if let Some(max_distance) = self.max_distance {
            body.insert("max_distance".into(), Value::from(max_distance));
        }
        if (self.boost - 1.0).abs() > f32::EPSILON {
            body.insert("boost".into(), Value::from(self.boost));
        }
        json_object("knn", body)
    }
}

fn json_object(name: &str, body: Map<String, Value>) -> Value {
    let mut outer = Map::new();
    outer.insert(name.to_string(), Value::Object(body));
    Value::Object(outer)
}

fn optional_number(
    pointer: &str,
    object: &Map<String, Value>,
    key: &str,
) -> Result<Option<f32>, SearchError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => match number.as_f64() {
            Some(value) if value.is_finite() => Ok(Some(value as f32)),
            _ => Err(SearchError::ParsingError {
                pointer: pointer_for(pointer, key),
                detail: format!("knn.{key} must be a finite number"),
            }),
        },
        Some(other) => Err(SearchError::ParsingError {
            pointer: pointer_for(pointer, key),
            detail: format!("knn.{key} must be a number, got {other}"),
        }),
    }
}

/// The per-clause engine results of one `_search`.
///
/// Each entry keeps its clause so [`crate::query::QueryNode::Knn`] can find the
/// resolution by structural equality; the map is `DocRef -> projected score`
/// with the clause's `boost` already applied.
#[derive(Debug, Clone, Default)]
pub struct KnnResolutions {
    clauses: Vec<(KnnClause, HashMap<DocRef, f32>)>,
    k: u32,
}

impl KnnResolutions {
    pub fn new(clauses: Vec<(KnnClause, HashMap<DocRef, f32>)>, k: u32) -> Self {
        Self { clauses, k }
    }

    pub fn empty() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.clauses.is_empty()
    }

    /// The largest `k` across the clauses: the default response size of a
    /// pure-k-NN request (an explicit `size` still wins).
    pub fn k(&self) -> u32 {
        self.k
    }

    /// The projected score of `doc` under `clause`, `None` when the engine did
    /// not return the document.
    pub fn get(&self, clause: &KnnClause, doc: DocRef) -> Option<f32> {
        self.clauses
            .iter()
            .find(|(candidate, _)| candidate == clause)
            .and_then(|(_, scores)| scores.get(&doc).copied())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pointer_of(error: &SearchError) -> Option<&str> {
        match error {
            SearchError::ParsingError { pointer, .. } => Some(pointer),
            _ => None,
        }
    }

    fn mapping() -> IndexMapping {
        IndexMapping::from_json(&json!({
            "properties": {
                "embedding": {
                    "type": "knn_vector",
                    "dimension": 3,
                    "method": {"name": "hnsw", "engine": "lucene", "space_type": "cosine"}
                },
                "kind": {"type": "keyword"}
            }
        }))
        .expect("mapping")
    }

    #[test]
    fn a_clause_round_trips_through_json() {
        let clause = KnnClause::from_json(
            "/knn",
            &json!({
                "field": "embedding",
                "vector": [1.0, 0.0, 0.0],
                "k": 4,
                "filter": {"term": {"kind": "a"}},
                "min_score": 0.25,
                "max_distance": 0.5,
                "boost": 2.0
            }),
        )
        .expect("parses");
        assert_eq!(clause.k, 4);
        assert_eq!(clause.field, "embedding");
        let encoded = clause.to_json();
        let decoded = KnnClause::from_json("/knn", &encoded["knn"]).expect("re-parses");
        assert_eq!(decoded, clause);
    }

    #[test]
    fn non_vector_field_and_out_of_bound_k_are_refused_by_name() {
        let mapping = mapping();
        let wrong_field = KnnClause::from_json(
            "/knn",
            &json!({"field": "kind", "vector": [1.0, 0.0, 0.0], "k": 1}),
        )
        .unwrap();
        let error = wrong_field.validate_against(&mapping).unwrap_err();
        assert!(
            error.to_string().contains("not a knn_vector field"),
            "{error}"
        );

        let too_many = KnnClause::from_json(
            "/knn",
            &json!({"field": "embedding", "vector": [1.0, 0.0, 0.0], "k": MAX_K + 1}),
        )
        .unwrap();
        let error = too_many.validate_against(&mapping).unwrap_err();
        assert!(error.to_string().contains("documented bound"), "{error}");
    }

    #[test]
    fn dimension_mismatch_is_refused() {
        let clause = KnnClause::from_json(
            "/knn",
            &json!({"field": "embedding", "vector": [1.0, 0.0], "k": 1}),
        )
        .unwrap();
        let error = clause.validate_against(&mapping()).unwrap_err();
        assert!(error.to_string().contains("dimension"), "{error}");
    }

    #[test]
    fn unknown_parameter_and_bad_bounds_are_pointer_precise() {
        let error = KnnClause::from_json(
            "/knn",
            &json!({"field": "embedding", "vector": [1.0], "k": 1, "num_candidates": 9}),
        )
        .unwrap_err();
        assert_eq!(pointer_of(&error), Some("/knn/num_candidates"));

        let error = KnnClause::from_json(
            "/knn",
            &json!({"field": "embedding", "vector": [1.0], "k": 1, "min_score": 2.0}),
        )
        .unwrap_err();
        assert_eq!(pointer_of(&error), Some("/knn/min_score"));
    }

    #[test]
    fn resolutions_lookup_by_structural_clause_equality() {
        let clause = KnnClause::from_json(
            "/knn",
            &json!({"field": "embedding", "vector": [1.0, 0.0, 0.0], "k": 2}),
        )
        .unwrap();
        let other = KnnClause::from_json(
            "/knn",
            &json!({"field": "embedding", "vector": [0.0, 1.0, 0.0], "k": 2}),
        )
        .unwrap();
        let doc = DocRef {
            segment: uuid::Uuid::nil(),
            doc: 7,
        };
        let mut scores = HashMap::new();
        scores.insert(doc, 0.75);
        let resolutions = KnnResolutions::new(vec![(clause.clone(), scores)], 2);
        assert_eq!(resolutions.get(&clause, doc), Some(0.75));
        assert_eq!(resolutions.get(&other, doc), None);
        assert_eq!(resolutions.k(), 2);
    }
}
