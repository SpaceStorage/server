//! Named vector error taxonomy (020 FR-004/FR-010/FR-025/FR-032/FR-083/FR-132/FR-152;
//! SC-003/SC-007). Every refusal names the offending field/parameter/dialect/
//! element — there is no silent success.

use thiserror::Error;

#[derive(Debug, Error, Clone, PartialEq)]
pub enum VectorError {
    /// A write/search whose dimension does not match the named vector's frozen
    /// dimension. Nothing is stored (FR-024/FR-025).
    #[error(
        "vector dimension mismatch{{vector:{vector_name},expected:{expected},got:{got}}}; constraint dims = {expected}"
    )]
    DimensionMismatch {
        vector_name: String,
        expected: u32,
        got: usize,
    },
    /// A declared dimension outside `1..=65536` (FR-021).
    #[error("vector dimension out of range{{field:{vector_name},dims:{dims}}}; constraint dims in 1..=65536")]
    DimensionOutOfRange { vector_name: String, dims: u32 },
    /// A zero-length vector (FR-021).
    #[error("empty vector refused{{vector:{vector_name}}}; a vector needs >= 1 element")]
    EmptyVector { vector_name: String },
    /// An element that cannot be represented in the declared datatype
    /// (FR-025) — names the element index and reason.
    #[error("vector element violated declared datatype{{datatype:{datatype},element:{element_index},reason:{reason}}}")]
    DatatypeElement {
        datatype: &'static str,
        element_index: usize,
        reason: &'static str,
    },
    /// A `cosine` comparison against a zero-norm vector — refused, never NaN
    /// (FR-032).
    #[error("zero-norm cosine refused{{vector:{vector_name}}}; cosine is undefined for a zero vector")]
    ZeroNormCosine { vector_name: String },
    /// A write naming a vector that is not declared on the collection (FR-024).
    #[error("unknown vector name{{name:{name},declared:{declared:?}}}")]
    UnknownVector { name: String, declared: Vec<String> },
    /// An in-place dimension/metric change — refused, points at `010` (FR-004).
    #[error(
        "vector {kind} change refused in place{{field:{field}}}; use data_transformation job (010 rewrite=vector_field)"
    )]
    FieldChangeRefused { field: String, kind: &'static str },
    /// A strict-mode constraint violation (FR-091).
    #[error("strict mode violation{{rule:{rule},detail:{detail}}}")]
    StrictViolation { rule: &'static str, detail: String },
    /// An expected-version write against a stale version — refused, nothing
    /// stored (FR-101).
    #[error("version conflict{{point:{point_id},expected:{expected},actual:{actual}}}; nothing stored")]
    VersionConflict {
        point_id: String,
        expected: u64,
        actual: u64,
    },
    /// An operation not in the type's registered operation set, or an unknown
    /// TypeOp — names both the type and the operation (FR-010).
    #[error("not_supported_by_type{{type:{type_name},op:{op}}}")]
    UnknownOperation { type_name: String, op: String },
    /// A dialect that cannot express an element on its wire — names the dialect
    /// and the element, with no silent downgrade (FR-132).
    #[error("dialect_cannot_express{{dialect:{dialect},element:{element}}}")]
    DialectCannotExpress {
        dialect: &'static str,
        element: String,
    },
    /// A capability that is Out-of-scope-for-now (FR-152/SC-007).
    #[error("out_of_scope{{capability:{capability}}}")]
    OutOfScope { capability: String },
    /// A canonical envelope that cannot be encoded/decoded: an unknown `$type`,
    /// a missing/future/unsupported `$v`, or a non-object body (FR-005).
    #[error("canonical_invalid{{detail:{detail}}}")]
    Canonical { detail: String },
    /// An out-of-range or unsupported search parameter — refused naming the
    /// parameter (FR-083). No parameter that changes semantics is silently
    /// ignored.
    #[error("invalid_parameter{{parameter:{parameter},detail:{detail}}}")]
    InvalidParameter {
        parameter: &'static str,
        detail: String,
    },
    /// An internal engine failure (never a user-caused refusal): a blocking-pool
    /// task could not complete. Named so it is never silently swallowed.
    #[error("internal{{detail:{detail}}}")]
    Internal { detail: String },
}

impl VectorError {
    /// Stable machine code for a named refusal.
    pub fn code(&self) -> &'static str {
        match self {
            Self::DimensionMismatch { .. } => "vector_dimension_mismatch",
            Self::DimensionOutOfRange { .. } => "vector_dimension_out_of_range",
            Self::EmptyVector { .. } => "vector_empty",
            Self::DatatypeElement { .. } => "vector_datatype_element",
            Self::ZeroNormCosine { .. } => "vector_zero_norm_cosine",
            Self::UnknownVector { .. } => "vector_unknown_name",
            Self::FieldChangeRefused { .. } => "vector_field_change_refused",
            Self::StrictViolation { .. } => "vector_strict_violation",
            Self::VersionConflict { .. } => "vector_version_conflict",
            Self::UnknownOperation { .. } => "not_supported_by_type",
            Self::DialectCannotExpress { .. } => "dialect_cannot_express",
            Self::OutOfScope { .. } => "out_of_scope",
            Self::Canonical { .. } => "canonical_invalid",
            Self::InvalidParameter { .. } => "vector_invalid_parameter",
            Self::Internal { .. } => "vector_internal",
        }
    }

    /// The offending search parameter named by an FR-083 refusal, when the error
    /// carries one (`limit`, `hnsw_ef`, `oversampling`, `lookup_from`, ...).
    pub fn parameter(&self) -> Option<&'static str> {
        match self {
            Self::InvalidParameter { parameter, .. } => Some(parameter),
            Self::UnknownVector { .. } => Some("vector_name"),
            Self::DimensionMismatch { .. } => Some("vector"),
            Self::DimensionOutOfRange { .. } => Some("dimension"),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// T014 (FR-004/FR-010/FR-025/FR-032/FR-083/FR-132/FR-152): every refusal names
    /// the offending field/parameter/dialect/element and nothing is a silent success.
    #[test]
    fn every_refusal_names_the_offending_field() {
        let cases: Vec<(VectorError, &[&str])> = vec![
            (
                VectorError::DimensionMismatch {
                    vector_name: "embedding".into(),
                    expected: 768,
                    got: 767,
                },
                &["embedding", "768", "767"],
            ),
            (
                VectorError::DimensionOutOfRange {
                    vector_name: "v".into(),
                    dims: 70000,
                },
                &["v", "70000", "65536"],
            ),
            (VectorError::EmptyVector { vector_name: "v".into() }, &["v"]),
            (
                VectorError::DatatypeElement {
                    datatype: "uint8",
                    element_index: 3,
                    reason: "value exceeds 255",
                },
                &["uint8", "3", "255"],
            ),
            (
                VectorError::ZeroNormCosine { vector_name: "v".into() },
                &["v", "cosine"],
            ),
            (
                VectorError::UnknownVector {
                    name: "nope".into(),
                    declared: vec!["a".into(), "b".into()],
                },
                &["nope", "a", "b"],
            ),
            (
                VectorError::FieldChangeRefused {
                    field: "embedding".into(),
                    kind: "dimension",
                },
                &["embedding", "dimension", "010"],
            ),
            (
                VectorError::StrictViolation {
                    rule: "unknown_vector",
                    detail: "extra".into(),
                },
                &["unknown_vector", "extra"],
            ),
            (
                VectorError::VersionConflict {
                    point_id: "p1".into(),
                    expected: 2,
                    actual: 5,
                },
                &["p1", "2", "5"],
            ),
            (
                VectorError::UnknownOperation {
                    type_name: "vector_collection".into(),
                    op: "listen".into(),
                },
                &["vector_collection", "listen"],
            ),
            (
                VectorError::DialectCannotExpress {
                    dialect: "cassandra",
                    element: "geo_polygon".into(),
                },
                &["cassandra", "geo_polygon"],
            ),
            (
                VectorError::OutOfScope {
                    capability: "gpu_ann".into(),
                },
                &["gpu_ann"],
            ),
        ];
        for (err, needles) in cases {
            let msg = err.to_string();
            for needle in needles {
                assert!(msg.contains(needle), "{err:?} message {msg:?} missing {needle:?}");
            }
            assert!(!err.code().is_empty());
        }
    }

    #[test]
    fn unknown_operation_maps_to_not_supported_by_type_code() {
        let err = VectorError::UnknownOperation {
            type_name: "vector_collection".into(),
            op: "listen".into(),
        };
        assert_eq!(err.code(), "not_supported_by_type");
    }
}
