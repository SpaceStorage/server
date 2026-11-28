//! `Point` — id/vectors/payload/version/shard_key (020 T034/T077).
//!
//! A point may carry **some or all** named vectors (FR-020). The write-side
//! `PointInput` is a single named-vector contribution that the store merges by
//! point id.

use serde_json::Value;
use std::collections::BTreeMap;

/// A stored point: its id, the named vectors it carries, an optional payload, a
/// monotonic version, and an optional shard key (FR-020/FR-101).
#[derive(Debug, Clone, PartialEq)]
pub struct Point {
    pub id: String,
    pub vectors: BTreeMap<String, Vec<f32>>,
    pub payload: Option<Value>,
    pub version: u64,
    pub shard_key: Option<Value>,
}

impl Point {
    /// A new point at version 1.
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            vectors: BTreeMap::new(),
            payload: None,
            version: 1,
            shard_key: None,
        }
    }

    /// Whether this point carries the named vector.
    pub fn has_vector(&self, name: &str) -> bool {
        self.vectors.contains_key(name)
    }
}

/// A write contribution: one id plus one named vector (and optional payload).
#[derive(Debug, Clone, PartialEq)]
pub struct PointInput {
    pub id: String,
    pub vector_name: String,
    pub vector: Vec<f32>,
    pub payload: Option<Value>,
}

impl PointInput {
    pub fn new(
        id: impl Into<String>,
        vector_name: impl Into<String>,
        vector: Vec<f32>,
    ) -> Self {
        Self {
            id: id.into(),
            vector_name: vector_name.into(),
            vector,
            payload: None,
        }
    }

    pub fn with_payload(mut self, payload: Value) -> Self {
        self.payload = Some(payload);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn point_input_carries_a_named_vector_and_payload() {
        let input = PointInput::new("p1", "dense", vec![1.0, 2.0])
            .with_payload(serde_json::json!({"g": "a"}));
        assert_eq!(input.id, "p1");
        assert_eq!(input.vector_name, "dense");
        assert_eq!(input.vector, vec![1.0, 2.0]);
        assert!(input.payload.is_some());
    }

    #[test]
    fn point_has_vector_reports_named_membership() {
        let mut p = Point::new("p1");
        assert!(!p.has_vector("dense"));
        p.vectors.insert("dense".into(), vec![1.0]);
        assert!(p.has_vector("dense"));
    }
}
