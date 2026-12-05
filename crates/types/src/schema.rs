use crate::error::TypeError;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ValueDomain {
    Bool,
    Int32,
    Int64,
    Uint64,
    Float32,
    Float64,
    Utf8,
    Bytes,
    Uuid,
    Timestamp,
    Jsonb,
    Null,
    /// Additive native-histogram value domain (`021` FR-021/US7). A histogram
    /// value is accepted only here, and a scalar value is never accepted on this
    /// domain; the structured encoding is owned by the `histogram` data kind
    /// (`021` T186).
    Histogram,
    /// Additive vector domain (020 FR-003). Dimension is validated on every write
    /// and search; an in-place dimension/metric change is refused and points at the
    /// `010` data-transformation job (FR-004).
    Vector {
        dims: u32,
        metric: VectorMetric,
        datatype: VectorDatatype,
        /// Idempotent per-named-vector `cosine` preprocessing (FR-032).
        cosine_preprocessing: bool,
    },
    /// Additive columnar domains (`025`). `UInt64`, `Int32`, `Int64`, `Float64`
    /// and `Bytes`/`Utf8` already exist above; these are the ClickHouse widths
    /// and time types the analytical engine adds.
    Int8,
    Int16,
    Uint8,
    Uint16,
    Uint32,
    /// Days since 1970-01-01.
    Date,
    /// Seconds since the Unix epoch, UTC.
    DateTime,
    /// Fixed-width byte string, already zero-padded on write.
    FixedString { len: u32 },
}

impl ValueDomain {
    /// Stable report spelling used by refusal messages and the columnar matrix.
    pub fn report_name(self) -> &'static str {
        match self {
            Self::Bool => "bool",
            Self::Int32 => "int32",
            Self::Int64 => "int64",
            Self::Uint64 => "uint64",
            Self::Float32 => "float32",
            Self::Float64 => "float64",
            Self::Utf8 => "utf8",
            Self::Bytes => "bytes",
            Self::Uuid => "uuid",
            Self::Timestamp => "timestamp",
            Self::Jsonb => "jsonb",
            Self::Null => "null",
            Self::Histogram => "histogram",
            Self::Vector { .. } => "vector",
            Self::Int8 => "int8",
            Self::Int16 => "int16",
            Self::Uint8 => "uint8",
            Self::Uint16 => "uint16",
            Self::Uint32 => "uint32",
            Self::Date => "date",
            Self::DateTime => "datetime",
            Self::FixedString { .. } => "fixed_string",
        }
    }
}

impl ValueDomain {
    /// First-binary widening lattice subset (FR-017b).
    pub fn widens_to(self, other: Self) -> bool {
        if self == other {
            return true;
        }
        matches!(
            (self, other),
            (Self::Int32, Self::Int64) | (Self::Float32, Self::Float64)
        )
    }
}

/// Vector dimension limits (020 FR-021): `1..=65536`.
pub const VECTOR_MIN_DIMS: u32 = 1;
pub const VECTOR_MAX_DIMS: u32 = 65536;

/// Distance metric for a vector domain (020 FR-030/FR-031). Aliases are normalised
/// on parse: `l2` ≡ `euclid`, `inner_product` ≡ `dot`, `l1` ≡ `manhattan`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VectorMetric {
    Cosine,
    Euclid,
    Dot,
    Manhattan,
}

/// Score ordering derived from a metric — clients never guess (FR-031).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScoreOrder {
    /// `cosine` / `dot` — a larger score is a better match.
    LargerBetter,
    /// `euclid` / `manhattan` — a smaller score is a better match.
    SmallerBetter,
}

impl ScoreOrder {
    /// Canonical machine name emitted on output (FR-031).
    pub fn canonical(self) -> &'static str {
        match self {
            Self::LargerBetter => "larger_better",
            Self::SmallerBetter => "smaller_better",
        }
    }
}

/// Canonical-name comparison, so a result can be asserted against the emitted
/// string form (`larger_better` / `smaller_better`) directly (FR-031).
impl PartialEq<&str> for ScoreOrder {
    fn eq(&self, other: &&str) -> bool {
        self.canonical() == *other
    }
}

impl VectorMetric {
    /// Canonical machine name emitted on output (FR-005).
    pub fn canonical(self) -> &'static str {
        match self {
            Self::Cosine => "cosine",
            Self::Euclid => "euclid",
            Self::Dot => "dot",
            Self::Manhattan => "manhattan",
        }
    }

    /// Alias-normalising parse (FR-030). `l2`/`inner_product`/`l1` are accepted.
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "cosine" => Some(Self::Cosine),
            "euclid" | "l2" => Some(Self::Euclid),
            "dot" | "inner_product" => Some(Self::Dot),
            "manhattan" | "l1" => Some(Self::Manhattan),
            _ => None,
        }
    }

    /// Larger-better for `cosine`/`dot`, smaller-better for `euclid`/`manhattan`.
    pub fn score_order(self) -> ScoreOrder {
        match self {
            Self::Cosine | Self::Dot => ScoreOrder::LargerBetter,
            Self::Euclid | Self::Manhattan => ScoreOrder::SmallerBetter,
        }
    }
}

/// Stored vector element type (020 FR-021). `packed` is an index/search
/// representation, never a stored canonical datatype (R32).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VectorDatatype {
    Float32,
    Float16,
    Uint8,
}

impl VectorDatatype {
    pub fn canonical(self) -> &'static str {
        match self {
            Self::Float32 => "float32",
            Self::Float16 => "float16",
            Self::Uint8 => "uint8",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "float32" | "f32" => Some(Self::Float32),
            "float16" | "f16" => Some(Self::Float16),
            "uint8" | "u8" => Some(Self::Uint8),
            _ => None,
        }
    }
}

/// Validate a vector field definition (FR-021/FR-025). A dimension outside
/// `1..=65536` is refused naming the constraint and the field; nothing is stored.
pub fn validate_vector_field(
    field: &str,
    dims: u32,
    _metric: VectorMetric,
    _datatype: VectorDatatype,
) -> Result<(), TypeError> {
    if !(VECTOR_MIN_DIMS..=VECTOR_MAX_DIMS).contains(&dims) {
        return Err(TypeError::VectorDimensionOutOfRange {
            field: field.to_string(),
            dims,
        });
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Field {
    pub name: String,
    pub domain: ValueDomain,
    pub nullable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContainerSchema {
    pub fields: Vec<Field>,
}

/// Accept additive / widening schema changes; refuse drop/rename/narrow (FR-017b).
/// An in-place dimension or metric change on a `Vector` field is refused with a
/// `010` transform pointer (FR-004).
pub fn is_additive_schema_change(
    from: &ContainerSchema,
    to: &ContainerSchema,
) -> Result<(), TypeError> {
    for prev in &from.fields {
        let Some(next) = to.fields.iter().find(|f| f.name == prev.name) else {
            return Err(TypeError::IncompatibleSchemaChange);
        };
        if prev.domain == next.domain {
            // identical domain — additive
        } else if let (
            ValueDomain::Vector {
                dims: prev_dims,
                metric: prev_metric,
                ..
            },
            ValueDomain::Vector {
                dims: next_dims,
                metric: next_metric,
                ..
            },
        ) = (prev.domain, next.domain)
        {
            if prev_dims != next_dims {
                return Err(TypeError::VectorFieldChangeRefused {
                    field: prev.name.clone(),
                    kind: "dimension",
                });
            }
            if prev_metric != next_metric {
                return Err(TypeError::VectorFieldChangeRefused {
                    field: prev.name.clone(),
                    kind: "metric",
                });
            }
            if !prev.domain.widens_to(next.domain) {
                return Err(TypeError::IncompatibleSchemaChange);
            }
        } else if !prev.domain.widens_to(next.domain) {
            return Err(TypeError::IncompatibleSchemaChange);
        }
        // nullable → non-null is a narrowing refuse
        if prev.nullable && !next.nullable {
            return Err(TypeError::IncompatibleSchemaChange);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vector_field(
        name: &str,
        dims: u32,
        metric: VectorMetric,
        datatype: VectorDatatype,
    ) -> Field {
        Field {
            name: name.into(),
            domain: ValueDomain::Vector {
                dims,
                metric,
                datatype,
                cosine_preprocessing: false,
            },
            nullable: true,
        }
    }

    /// T009 (FR-003/FR-004; SC-003): dims `1..=65536` accepted, out-of-range refused.
    #[test]
    fn vector_dims_range_accepted_and_out_of_range_refused() {
        assert!(
            validate_vector_field("v", 1, VectorMetric::Cosine, VectorDatatype::Float32).is_ok()
        );
        assert!(
            validate_vector_field("v", 65536, VectorMetric::Euclid, VectorDatatype::Float16)
                .is_ok()
        );
        let low = validate_vector_field("v", 0, VectorMetric::Cosine, VectorDatatype::Float32)
            .unwrap_err();
        assert!(low.to_string().contains("v"), "{low}");
        assert!(low.to_string().contains("65536"), "{low}");
        let high = validate_vector_field("v", 65537, VectorMetric::Cosine, VectorDatatype::Float32)
            .unwrap_err();
        assert!(high.to_string().contains("65537"), "{high}");
    }

    /// T009 (FR-030): metric aliases normalise to the canonical id.
    #[test]
    fn metric_aliases_normalise_and_score_order() {
        for (raw, want) in [
            ("cosine", VectorMetric::Cosine),
            ("euclid", VectorMetric::Euclid),
            ("l2", VectorMetric::Euclid),
            ("dot", VectorMetric::Dot),
            ("inner_product", VectorMetric::Dot),
            ("manhattan", VectorMetric::Manhattan),
            ("l1", VectorMetric::Manhattan),
            ("  L2 ", VectorMetric::Euclid),
        ] {
            assert_eq!(VectorMetric::parse(raw), Some(want), "alias {raw}");
        }
        assert_eq!(VectorMetric::parse("hamming"), None);
        assert_eq!(VectorMetric::Cosine.score_order(), ScoreOrder::LargerBetter);
        assert_eq!(VectorMetric::Dot.score_order(), ScoreOrder::LargerBetter);
        assert_eq!(
            VectorMetric::Euclid.score_order(),
            ScoreOrder::SmallerBetter
        );
        assert_eq!(
            VectorMetric::Manhattan.score_order(),
            ScoreOrder::SmallerBetter
        );
    }

    /// T009 (FR-021): datatype ids accepted.
    #[test]
    fn datatype_parse_accepts_registered_ids() {
        assert_eq!(
            VectorDatatype::parse("float32"),
            Some(VectorDatatype::Float32)
        );
        assert_eq!(
            VectorDatatype::parse("float16"),
            Some(VectorDatatype::Float16)
        );
        assert_eq!(VectorDatatype::parse("uint8"), Some(VectorDatatype::Uint8));
        assert_eq!(VectorDatatype::parse("float64"), None);
    }

    /// T009 (FR-004): in-place dimension/metric change is refused naming the field
    /// and pointing at the `010` transform.
    #[test]
    fn in_place_vector_dim_or_metric_change_refused_with_010_pointer() {
        let before = ContainerSchema {
            fields: vec![
                vector_field(
                    "embedding",
                    768,
                    VectorMetric::Cosine,
                    VectorDatatype::Float32,
                ),
                Field {
                    name: "id".into(),
                    domain: ValueDomain::Uuid,
                    nullable: false,
                },
            ],
        };
        let dim_changed = ContainerSchema {
            fields: vec![
                vector_field(
                    "embedding",
                    512,
                    VectorMetric::Cosine,
                    VectorDatatype::Float32,
                ),
                Field {
                    name: "id".into(),
                    domain: ValueDomain::Uuid,
                    nullable: false,
                },
            ],
        };
        let err = is_additive_schema_change(&before, &dim_changed).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("embedding"), "{msg}");
        assert!(msg.contains("dimension"), "{msg}");
        assert!(msg.contains("010"), "{msg}");

        let metric_changed = ContainerSchema {
            fields: vec![
                vector_field(
                    "embedding",
                    768,
                    VectorMetric::Euclid,
                    VectorDatatype::Float32,
                ),
                Field {
                    name: "id".into(),
                    domain: ValueDomain::Uuid,
                    nullable: false,
                },
            ],
        };
        let err = is_additive_schema_change(&before, &metric_changed).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("embedding"), "{msg}");
        assert!(msg.contains("metric"), "{msg}");
        assert!(msg.contains("010"), "{msg}");

        // Identical vector field is additive (accepted).
        assert!(is_additive_schema_change(&before, &before.clone()).is_ok());
    }

    /// The existing widening lattice is unchanged by the additive vector variant.
    #[test]
    fn widening_lattice_unchanged() {
        assert!(ValueDomain::Int32.widens_to(ValueDomain::Int64));
        assert!(ValueDomain::Float32.widens_to(ValueDomain::Float64));
        assert!(!ValueDomain::Int64.widens_to(ValueDomain::Int32));
        assert!(
            !ValueDomain::Vector {
                dims: 4,
                metric: VectorMetric::Cosine,
                datatype: VectorDatatype::Float32,
                cosine_preprocessing: false,
            }
            .widens_to(ValueDomain::Vector {
                dims: 8,
                metric: VectorMetric::Cosine,
                datatype: VectorDatatype::Float32,
                cosine_preprocessing: false,
            })
        );
    }

    /// T024: every additive columnar domain has a stable report spelling. The
    /// expected names are written out so a rename fails this test.
    #[test]
    fn columnar_domains_have_stable_report_names() {
        assert_eq!(ValueDomain::Int8.report_name(), "int8");
        assert_eq!(ValueDomain::Int16.report_name(), "int16");
        assert_eq!(ValueDomain::Uint8.report_name(), "uint8");
        assert_eq!(ValueDomain::Uint16.report_name(), "uint16");
        assert_eq!(ValueDomain::Uint32.report_name(), "uint32");
        assert_eq!(ValueDomain::Date.report_name(), "date");
        assert_eq!(ValueDomain::DateTime.report_name(), "datetime");
        assert_eq!(
            ValueDomain::FixedString { len: 16 }.report_name(),
            "fixed_string"
        );
        // Existing spellings are unchanged.
        assert_eq!(ValueDomain::Uint64.report_name(), "uint64");
        assert_eq!(ValueDomain::Utf8.report_name(), "utf8");
    }
}
