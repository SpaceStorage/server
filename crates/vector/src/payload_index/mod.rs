//! Payload field indexes, forward-only (020 T051/T052; FR-060).
//!
//! One index per field per kind, creatable per field (nested paths allowed).
//! The effect is **forward-only**: a point written before the index existed is
//! never backfilled, and a query over such a field remains correct via the
//! fallback path (FR-064). The v1 index scopes a field's leaf operators to the
//! forward-indexed values and answers "is this leaf index-backed for this kind"
//! so the search result reports `index_used` honestly.

use crate::error::VectorError;
use crate::filter::{leaf_matches, EvalCtx, FilterLeaf, MatchMode};
use crate::lifecycle::PointStore;
use crate::model::payload::resolve_path;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// The payload field index kinds (FR-060).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayloadIndexKind {
    Keyword,
    Integer,
    Float,
    Geo,
    Datetime,
    FulltextBm25,
    Bool,
    Uuid,
    Null,
    Facet,
}

impl PayloadIndexKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Keyword => "keyword",
            Self::Integer => "integer",
            Self::Float => "float",
            Self::Geo => "geo",
            Self::Datetime => "datetime",
            Self::FulltextBm25 => "fulltext_bm25",
            Self::Bool => "bool",
            Self::Uuid => "uuid",
            Self::Null => "null",
            Self::Facet => "facet",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "keyword" => Some(Self::Keyword),
            "integer" | "int" => Some(Self::Integer),
            "float" => Some(Self::Float),
            "geo" => Some(Self::Geo),
            "datetime" => Some(Self::Datetime),
            "fulltext_bm25" | "fulltext" | "text" | "bm25" => Some(Self::FulltextBm25),
            "bool" | "boolean" => Some(Self::Bool),
            "uuid" => Some(Self::Uuid),
            "null" => Some(Self::Null),
            "facet" => Some(Self::Facet),
            _ => None,
        }
    }

    /// Whether this kind answers a given leaf operator (FR-060).
    pub fn supports(self, leaf: &FilterLeaf) -> bool {
        match (self, leaf) {
            (
                Self::Keyword,
                FilterLeaf::Match {
                    mode: MatchMode::Value | MatchMode::Text | MatchMode::TextAny | MatchMode::Phrase | MatchMode::Prefix | MatchMode::Substring | MatchMode::Any | MatchMode::Except,
                    ..
                },
            ) => true,
            (Self::Keyword | Self::Integer | Self::Float, FilterLeaf::Range { .. }) => true,
            (Self::Keyword | Self::Integer | Self::Float, FilterLeaf::ValuesCount { .. }) => true,
            (
                Self::Integer,
                FilterLeaf::Match {
                    mode: MatchMode::Value | MatchMode::Any | MatchMode::Except,
                    ..
                },
            ) => true,
            (
                Self::Float | Self::Bool | Self::Uuid | Self::Facet,
                FilterLeaf::Match {
                    mode: MatchMode::Value | MatchMode::Any | MatchMode::Except,
                    ..
                },
            ) => true,
            (Self::Datetime, FilterLeaf::Range { .. }) => true,
            (Self::Null, FilterLeaf::IsNull { .. } | FilterLeaf::IsEmpty { .. }) => true,
            (
                Self::Geo,
                FilterLeaf::GeoBoundingBox { .. }
                | FilterLeaf::GeoRadius { .. }
                | FilterLeaf::GeoPolygon { .. },
            ) => true,
            (
                Self::FulltextBm25,
                FilterLeaf::Match {
                    mode: MatchMode::Text | MatchMode::TextAny | MatchMode::Phrase | MatchMode::Value,
                    ..
                },
            ) => true,
            _ => false,
        }
    }
}

/// A forward-only payload field index: the field's value for every point that
/// was written at or after the index was created.
#[derive(Debug, Clone)]
pub struct FieldIndex {
    field: String,
    kind: PayloadIndexKind,
    created_at: u64,
    /// id → resolved field value (`None` when the path is absent).
    values: BTreeMap<String, Option<Value>>,
}

impl FieldIndex {
    pub fn field(&self) -> &str {
        &self.field
    }

    pub fn kind(&self) -> PayloadIndexKind {
        self.kind
    }

    pub fn created_at(&self) -> u64 {
        self.created_at
    }

    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Whether `id`'s current payload revision was fed into this index.
    pub fn is_covered(&self, id: &str) -> bool {
        self.values.contains_key(id)
    }

    /// The ids this index answers for `leaf`, or `None` when the kind cannot
    /// answer the operator (the caller must fall back) or the leaf targets a
    /// different field.
    pub fn query(&self, leaf: &FilterLeaf) -> Option<BTreeSet<String>> {
        if leaf.field() != Some(self.field.as_str()) || !self.kind.supports(leaf) {
            return None;
        }
        let empty = BTreeMap::new();
        let mut matched = BTreeSet::new();
        for (id, value) in &self.values {
            let payload = nest(&self.field, value.as_ref());
            let ctx = EvalCtx {
                id,
                payload: Some(&payload),
                vectors: &empty,
            };
            if leaf_matches(leaf, &ctx) {
                matched.insert(id.clone());
            }
        }
        Some(matched)
    }
}

/// Rebuild the synthetic `{a: {b: value}}` payload the field resolver expects.
fn nest(field: &str, value: Option<&Value>) -> Value {
    let mut segments: Vec<&str> = field.split('.').collect();
    let Some(last) = segments.pop() else {
        return Value::Object(serde_json::Map::new());
    };
    let Some(value) = value else {
        // The path was absent; an empty object resolves the path to `None`.
        return Value::Object(serde_json::Map::new());
    };
    let mut object = serde_json::Map::new();
    object.insert(last.to_string(), value.clone());
    for segment in segments.into_iter().rev() {
        let mut wrapper = serde_json::Map::new();
        wrapper.insert(segment.to_string(), Value::Object(object));
        object = wrapper;
    }
    Value::Object(object)
}

/// The per-collection set of payload indexes (FR-060).
#[derive(Debug, Clone, Default)]
pub struct PayloadIndexRegistry {
    fields: BTreeMap<String, FieldIndex>,
}

impl PayloadIndexRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a forward-only index on `field` at the current version.
    pub fn create(
        &mut self,
        field: &str,
        kind: PayloadIndexKind,
        created_at: u64,
    ) -> Result<(), VectorError> {
        if field.trim().is_empty() {
            return Err(VectorError::InvalidParameter {
                parameter: "field",
                detail: "a payload index needs a field path".into(),
            });
        }
        if self.fields.contains_key(field) {
            return Err(VectorError::InvalidParameter {
                parameter: "field",
                detail: format!("payload index on {field} already exists"),
            });
        }
        self.fields.insert(
            field.to_string(),
            FieldIndex {
                field: field.to_string(),
                kind,
                created_at,
                values: BTreeMap::new(),
            },
        );
        Ok(())
    }

    /// Index a point's payload revision. Only fields whose index predates the
    /// write are updated (forward-only, FR-060).
    pub fn index_point(&mut self, id: &str, payload: Option<&Value>, version: u64) {
        for index in self.fields.values_mut() {
            if version < index.created_at {
                continue;
            }
            let value = payload
                .and_then(|p| resolve_path(p, &index.field))
                .cloned();
            index.values.insert(id.to_string(), value);
        }
    }

    /// Drop a point from every index (called when a point is deleted).
    pub fn remove_point(&mut self, id: &str) {
        for index in self.fields.values_mut() {
            index.values.remove(id);
        }
    }

    pub fn get(&self, field: &str) -> Option<&FieldIndex> {
        self.fields.get(field)
    }

    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }

    pub fn len(&self) -> usize {
        self.fields.len()
    }

    /// The declared `(field, kind)` specs (used by snapshots, FR-093).
    pub fn specs(&self) -> Vec<(String, PayloadIndexKind)> {
        self.fields
            .values()
            .map(|index| (index.field.clone(), index.kind))
            .collect()
    }

    /// Recreate the declared indexes from a snapshot, effective from version 0
    /// so every restored point is covered (FR-093).
    pub fn restore(&mut self, specs: &[(String, PayloadIndexKind)]) {
        for (field, kind) in specs {
            let _ = self.create(field, *kind, 0);
        }
    }

    /// The ids matching `filter`, plus whether every leaf was answered by an
    /// index (FR-064). Delegates to the shared boolean evaluator.
    pub fn matching_ids(
        &self,
        filter: &crate::filter::Filter,
        store: &PointStore,
    ) -> (BTreeSet<String>, bool) {
        crate::filter::matching_ids(filter, self, store)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// T048 (FR-060): each kind answers its documented operators and indexing is
    /// forward-only.
    #[test]
    fn each_kind_answers_its_queryable_operators() {
        let mut reg = PayloadIndexRegistry::new();
        let mut store = PointStore::new();
        let version = store.upsert_vector(
            "p1",
            "dense",
            vec![1.0],
            Some(json!({
                "genre": "a",
                "n": 5,
                "x": 1.5,
                "flag": true,
                "uid": "u1",
                "opt": null,
                "created": "2021-01-01T00:00:00Z",
                "loc": {"lon": 1.0, "lat": 1.0},
                "text": "quick brown fox",
                "tag": "red",
            })),
        );

        for (field, kind) in [
            ("genre", PayloadIndexKind::Keyword),
            ("n", PayloadIndexKind::Integer),
            ("x", PayloadIndexKind::Float),
            ("flag", PayloadIndexKind::Bool),
            ("uid", PayloadIndexKind::Uuid),
            ("opt", PayloadIndexKind::Null),
            ("created", PayloadIndexKind::Datetime),
            ("loc", PayloadIndexKind::Geo),
            ("text", PayloadIndexKind::FulltextBm25),
            ("tag", PayloadIndexKind::Facet),
        ] {
            reg.create(field, kind, 0).unwrap();
        }
        reg.index_point(
            "p1",
            store.get("p1").and_then(|p| p.payload.as_ref()),
            version,
        );

        let hit = |field: &str, leaf: FilterLeaf| -> bool {
            reg.get(field)
                .and_then(|i| i.query(&leaf))
                .is_some_and(|s| s.contains("p1"))
        };

        assert!(hit("genre", FilterLeaf::match_value("genre", "a")));
        assert!(hit("genre", FilterLeaf::match_prefix("genre", "a")));
        assert!(hit("genre", FilterLeaf::match_text("genre", "a")));
        assert!(hit(
            "n",
            FilterLeaf::range("n", Some(json!(4)), None, None, None)
        ));
        assert!(hit(
            "x",
            FilterLeaf::range("x", None, None, None, Some(json!(2.0)))
        ));
        assert!(hit("flag", FilterLeaf::match_value("flag", true)));
        assert!(hit("uid", FilterLeaf::match_value("uid", "u1")));
        assert!(hit("opt", FilterLeaf::is_null("opt")));
        assert!(hit(
            "created",
            FilterLeaf::range("created", Some(json!("2020-01-01T00:00:00Z")), None, None, None)
        ));
        assert!(hit(
            "loc",
            FilterLeaf::geo_radius("loc", [1.0, 1.0], 1.0)
        ));
        assert!(hit("text", FilterLeaf::match_text("text", "quick fox")));
        assert!(hit("tag", FilterLeaf::match_value("tag", "red")));

        // An operator the kind cannot answer returns `None` → fallback.
        assert!(reg
            .get("flag")
            .and_then(|i| i.query(&FilterLeaf::range("flag", Some(json!(0)), None, None, None)))
            .is_none());
    }

    #[test]
    fn indexing_is_forward_only() {
        let mut reg = PayloadIndexRegistry::new();
        let mut store = PointStore::new();
        // p1 written *before* the index exists.
        let v1 = store.upsert_vector("p1", "dense", vec![1.0], Some(json!({"genre": "a"})));
        reg.create("genre", PayloadIndexKind::Keyword, v1 + 1).unwrap();
        assert!(!reg.get("genre").unwrap().is_covered("p1"));
        let _ = v1;

        // p2 written *after* the index exists.
        let v2 = store.upsert_vector("p2", "dense", vec![1.0], Some(json!({"genre": "a"})));
        reg.index_point("p2", Some(&json!({"genre": "a"})), v2);
        assert!(reg.get("genre").unwrap().is_covered("p2"));
    }

    #[test]
    fn a_field_leaf_for_a_missing_index_has_no_entry() {
        let reg = PayloadIndexRegistry::new();
        assert!(reg.get("genre").is_none());
    }
}
