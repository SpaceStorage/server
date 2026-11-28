//! Canonical vector payloads (020 FR-005 / `003` FR-042; contract §4).
//!
//! The canonical envelope is RFC 8785-style and protocol-neutral:
//! `{"$d": …, "$type": "<type>/<kind>", "$v": <version>}`. Exactly one
//! self-describing, versioned representation per type; earlier accepted versions
//! are read on input and the current version is emitted on output. This module
//! carries the byte-level encode/decode over the pure registry in
//! `spacestorage_types::canonical`.

use crate::error::VectorError;
use serde_json::{json, Value};
use spacestorage_types::canonical::{CanonicalKind, CANONICAL_ENVELOPE_KEYS};

/// A decoded canonical value: its registered kind, payload, and input version.
#[derive(Debug, Clone, PartialEq)]
pub struct CanonicalValue {
    pub kind: &'static CanonicalKind,
    pub data: Value,
    pub version: u32,
}

/// The six `$type` paths registered for the vector engine (contract §4).
pub const VECTOR_TYPE_PATHS: &[&str] = &[
    "vector/dense",
    "vector/sparse",
    "vector/multivector",
    "vector_collection/collection",
    "vector_search/result",
    "vector_search/knn_args",
];

/// The canonical envelope keys, in emission order.
pub fn envelope_keys() -> &'static [&'static str] {
    CANONICAL_ENVELOPE_KEYS
}

/// Encode `data` for `type_path`, emitting the **current** version (FR-005).
pub fn encode(type_path: &str, data: Value) -> Result<Value, VectorError> {
    let kind = spacestorage_types::canonical::vector_canonical_kind(type_path).ok_or_else(|| {
        VectorError::Canonical {
            detail: format!("unknown $type {type_path}"),
        }
    })?;
    Ok(json!({ "$d": data, "$type": kind.type_path, "$v": kind.current_version }))
}

/// Decode a canonical envelope, accepting any earlier version still on the
/// accepted list (FR-005).
pub fn decode(input: &Value) -> Result<CanonicalValue, VectorError> {
    let obj = input.as_object().ok_or_else(|| VectorError::Canonical {
        detail: "envelope is not an object".into(),
    })?;
    let type_path = obj
        .get("$type")
        .and_then(Value::as_str)
        .ok_or_else(|| VectorError::Canonical {
            detail: "missing $type".into(),
        })?;
    let version = obj
        .get("$v")
        .and_then(Value::as_u64)
        .ok_or_else(|| VectorError::Canonical {
            detail: "missing $v".into(),
        })? as u32;
    let data = obj
        .get("$d")
        .cloned()
        .ok_or_else(|| VectorError::Canonical {
            detail: "missing $d".into(),
        })?;
    let kind = spacestorage_types::canonical::vector_canonical_kind(type_path).ok_or_else(|| {
        VectorError::Canonical {
            detail: format!("unknown $type {type_path}"),
        }
    })?;
    if !kind.accepted_versions.contains(&version) {
        return Err(VectorError::Canonical {
            detail: format!("version {version} not accepted for {type_path}"),
        });
    }
    Ok(CanonicalValue {
        kind,
        data,
        version,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// T011 (FR-005): every new `$type` kind round-trips; the current version is
    /// emitted; an accepted earlier version is read on input.
    #[test]
    fn every_vector_kind_round_trips_at_current_version() {
        assert_eq!(VECTOR_TYPE_PATHS.len(), 6);
        for path in VECTOR_TYPE_PATHS {
            let payload = json!({ "marker": path });
            let encoded = encode(path, payload.clone()).unwrap();
            assert_eq!(encoded["$type"], json!(path));
            assert_eq!(encoded["$v"], json!(1));
            assert_eq!(encoded["$d"], payload);

            let decoded = decode(&encoded).unwrap();
            assert_eq!(decoded.kind.type_path, *path);
            assert_eq!(decoded.version, 1);
            assert_eq!(decoded.data, payload);

            // An earlier accepted version (1) is read on input.
            let earlier = json!({ "$d": payload, "$type": path, "$v": 1 });
            let decoded = decode(&earlier).unwrap();
            assert_eq!(decoded.version, 1);
        }
    }

    #[test]
    fn unknown_kind_and_missing_keys_are_refused() {
        assert!(decode(&json!({ "$d": {}, "$type": "vector/nope", "$v": 1 })).is_err());
        assert!(decode(&json!({ "$type": "vector/dense", "$v": 1 })).is_err());
        assert!(encode("vector/nope", json!({})).is_err());
        assert_eq!(envelope_keys(), &["$d", "$type", "$v"]);
    }

    #[test]
    fn unaccepted_future_version_is_refused_on_input() {
        let future = json!({ "$d": {}, "$type": "vector/dense", "$v": 99 });
        assert!(decode(&future).is_err());
    }
}
