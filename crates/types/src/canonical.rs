//! Canonical-representation registry (020 FR-005 / `003` FR-042).
//!
//! The canonical envelope is protocol-neutral and RFC 8785-style
//! (`{"$d": …, "$type": "<type>/<kind>", "$v": <version>}`). This module holds the
//! pure kind registry + version policy so `crates/types` needs no JSON
//! dependency; `crates/vector::canonical` implements the byte-level encode/decode.
//!
//! Rules (contract §4): exactly one self-describing, versioned representation per
//! type; earlier accepted versions are read on input and the current version is
//! emitted on output.

/// The canonical envelope keys, in emission order.
pub const CANONICAL_ENVELOPE_KEYS: &[&str] = &["$d", "$type", "$v"];

/// One canonical kind: its `$type` path, current emitted version, and the set of
/// earlier versions still accepted on input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CanonicalKind {
    pub type_path: &'static str,
    pub current_version: u32,
    pub accepted_versions: &'static [u32],
}

impl CanonicalKind {
    /// Whether `version` is still read on input (`021` FR-004).
    pub fn accepts_on_input(self, version: u32) -> bool {
        self.accepted_versions.contains(&version)
    }

    /// The version this build emits on output.
    pub fn emits(self) -> u32 {
        self.current_version
    }
}

/// The six vector canonical kinds (all version 1). See
/// `contracts/type-registration.md` §4.
pub const VECTOR_CANONICAL_KINDS: &[CanonicalKind] = &[
    CanonicalKind {
        type_path: "vector/dense",
        current_version: 1,
        accepted_versions: &[1],
    },
    CanonicalKind {
        type_path: "vector/sparse",
        current_version: 1,
        accepted_versions: &[1],
    },
    CanonicalKind {
        type_path: "vector/multivector",
        current_version: 1,
        accepted_versions: &[1],
    },
    CanonicalKind {
        type_path: "vector_collection/collection",
        current_version: 1,
        accepted_versions: &[1],
    },
    CanonicalKind {
        type_path: "vector_search/result",
        current_version: 1,
        accepted_versions: &[1],
    },
    CanonicalKind {
        type_path: "vector_search/knn_args",
        current_version: 1,
        accepted_versions: &[1],
    },
];

/// Look up a vector canonical kind by its `$type` path.
pub fn vector_canonical_kind(type_path: &str) -> Option<&'static CanonicalKind> {
    VECTOR_CANONICAL_KINDS
        .iter()
        .find(|k| k.type_path == type_path)
}

/// Whether `version` is still accepted on input for `type_path`.
pub fn vector_accepts_version(type_path: &str, version: u32) -> bool {
    vector_canonical_kind(type_path)
        .map(|k| k.accepted_versions.contains(&version))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn six_vector_kinds_at_version_one() {
        assert_eq!(VECTOR_CANONICAL_KINDS.len(), 6);
        for k in VECTOR_CANONICAL_KINDS {
            assert_eq!(k.current_version, 1, "{}", k.type_path);
            assert!(k.accepted_versions.contains(&1), "{}", k.type_path);
        }
        assert!(vector_canonical_kind("vector/dense").is_some());
        assert!(vector_canonical_kind("vector/nope").is_none());
        assert!(vector_accepts_version("vector/sparse", 1));
        assert!(!vector_accepts_version("vector/sparse", 2));
    }
}
