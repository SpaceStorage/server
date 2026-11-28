//! float32/float16/uint8 representations + element validation (020 T033).
//!
//! No parallel datatype hierarchy: the vocabulary is
//! [`spacestorage_types::VectorDatatype`]. This module adds the engine-facing
//! element validation and the declared-precision rounding the canonical stored
//! value uses (FR-021/FR-025; SC-003).

use crate::error::VectorError;
use half::f16;
use spacestorage_types::{VectorDatatype, VECTOR_MAX_DIMS, VECTOR_MIN_DIMS};

/// Smallest declared vector dimension (FR-021).
pub const MIN_DIMS: u32 = VECTOR_MIN_DIMS;
/// Largest declared vector dimension (FR-021).
pub const MAX_DIMS: u32 = VECTOR_MAX_DIMS;

/// Whether a declared dimension is inside `1..=65536` (FR-021).
pub fn dims_in_range(dims: u32) -> bool {
    (MIN_DIMS..=MAX_DIMS).contains(&dims)
}

/// Validate a declared dimension, naming the field and constraint on refusal.
pub fn validate_dim(vector_name: &str, dims: u32) -> Result<(), VectorError> {
    if dims_in_range(dims) {
        Ok(())
    } else {
        Err(VectorError::DimensionOutOfRange {
            vector_name: vector_name.to_string(),
            dims,
        })
    }
}

/// A dense vector in a declared datatype: the canonical stored value at the
/// declared precision. `float16` is rounded to `half::f16`; `uint8` is rounded
/// to an integer in `0..=255`.
#[derive(Debug, Clone, PartialEq)]
pub struct DenseVector {
    pub datatype: VectorDatatype,
    pub elements: Vec<f32>,
}

impl DenseVector {
    /// Construct a dense vector, refusing an empty vector and any element that
    /// cannot be represented in the declared datatype — naming the element index
    /// and reason (FR-021/FR-025).
    pub fn new(
        vector_name: &str,
        datatype: VectorDatatype,
        elements: Vec<f32>,
    ) -> Result<Self, VectorError> {
        if elements.is_empty() {
            return Err(VectorError::EmptyVector {
                vector_name: vector_name.to_string(),
            });
        }
        let mut stored = Vec::with_capacity(elements.len());
        for (element_index, value) in elements.into_iter().enumerate() {
            stored.push(encode_element(datatype, element_index, value)?);
        }
        Ok(Self {
            datatype,
            elements: stored,
        })
    }

    /// Number of elements (the vector's dimension as supplied).
    pub fn dim(&self) -> usize {
        self.elements.len()
    }
}

fn encode_element(
    datatype: VectorDatatype,
    element_index: usize,
    value: f32,
) -> Result<f32, VectorError> {
    let datatype_name = datatype.canonical();
    if value.is_nan() {
        return Err(VectorError::DatatypeElement {
            datatype: datatype_name,
            element_index,
            reason: "value is not a number (NaN)",
        });
    }
    match datatype {
        VectorDatatype::Float32 => {
            if value.is_infinite() {
                return Err(VectorError::DatatypeElement {
                    datatype: datatype_name,
                    element_index,
                    reason: "value is not finite (infinity)",
                });
            }
            Ok(value)
        }
        VectorDatatype::Float16 => {
            if value.is_infinite() {
                return Err(VectorError::DatatypeElement {
                    datatype: datatype_name,
                    element_index,
                    reason: "value is not finite (infinity)",
                });
            }
            Ok(f16::from_f32(value).to_f32())
        }
        VectorDatatype::Uint8 => {
            if !(0.0..=255.0).contains(&value) {
                return Err(VectorError::DatatypeElement {
                    datatype: datatype_name,
                    element_index,
                    reason: "value exceeds 255 (uint8 range 0..=255)",
                });
            }
            Ok(value.round())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::VectorError;
    use spacestorage_types::VectorDatatype;

    #[test]
    fn dimension_range_one_to_65536_enforced() {
        assert_eq!(MIN_DIMS, 1);
        assert_eq!(MAX_DIMS, 65536);
        assert!(dims_in_range(1));
        assert!(dims_in_range(65536));
        assert!(!dims_in_range(0));
        assert!(!dims_in_range(65537));

        let low = validate_dim("embedding", 0).unwrap_err();
        assert!(low.to_string().contains("65536") || low.to_string().contains("1"), "{low}");
        let high = validate_dim("embedding", 65537).unwrap_err();
        assert!(high.to_string().contains("65537"), "{high}");
        assert!(validate_dim("embedding", 768).is_ok());
    }

    #[test]
    fn float32_round_trips_and_refuses_nan_infinity_naming_element() {
        let d = DenseVector::new(
            "embedding",
            VectorDatatype::Float32,
            vec![0.5, -1.25, 3.0],
        )
        .unwrap();
        assert_eq!(d.elements, vec![0.5, -1.25, 3.0]);
        assert_eq!(d.datatype, VectorDatatype::Float32);
        assert_eq!(d.dim(), 3);

        let nan = DenseVector::new("embedding", VectorDatatype::Float32, vec![1.0, f32::NAN])
            .unwrap_err();
        match nan {
            VectorError::DatatypeElement { element_index, .. } => assert_eq!(element_index, 1),
            other => panic!("{other:?}"),
        }
        let inf = DenseVector::new("embedding", VectorDatatype::Float32, vec![f32::INFINITY])
            .unwrap_err();
        assert!(matches!(
            inf,
            VectorError::DatatypeElement { element_index: 0, .. }
        ));
    }

    #[test]
    fn float16_round_trips_at_the_declared_precision() {
        let d = DenseVector::new("embedding", VectorDatatype::Float16, vec![0.1, 0.2, 1.0]).unwrap();
        // Re-encoding the already-rounded elements is stable (idempotent).
        let again =
            DenseVector::new("embedding", VectorDatatype::Float16, d.elements.clone()).unwrap();
        assert_eq!(d.elements, again.elements);
        // f16 has less precision than f32, so 0.1 is represented approximately.
        assert!((d.elements[0] - 0.1).abs() < 1e-3);
    }

    #[test]
    fn uint8_refuses_out_of_range_naming_the_offending_element() {
        let d = DenseVector::new("embedding", VectorDatatype::Uint8, vec![0.0, 255.0]).unwrap();
        assert_eq!(d.elements, vec![0.0, 255.0]);
        let err =
            DenseVector::new("embedding", VectorDatatype::Uint8, vec![1.0, 256.0]).unwrap_err();
        match err {
            VectorError::DatatypeElement { element_index, reason, .. } => {
                assert_eq!(element_index, 1);
                assert!(reason.contains("255"), "{reason}");
            }
            other => panic!("{other:?}"),
        }
        // NaN is not a valid uint8 element either.
        assert!(matches!(
            DenseVector::new("embedding", VectorDatatype::Uint8, vec![f32::NAN]),
            Err(VectorError::DatatypeElement { element_index: 0, .. })
        ));
    }

    #[test]
    fn empty_vector_is_refused() {
        match DenseVector::new("embedding", VectorDatatype::Float32, vec![]) {
            Err(VectorError::EmptyVector { vector_name }) => assert_eq!(vector_name, "embedding"),
            other => panic!("{other:?}"),
        }
    }
}
