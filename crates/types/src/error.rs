use thiserror::Error;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum TypeError {
    #[error("unknown type")]
    UnknownType,
    #[error("not creatable")]
    NotCreatable,
    #[error("already exists")]
    AlreadyExists,
    #[error("schema required")]
    SchemaRequired,
    #[error("multi_active unsupported")]
    MultiActiveUnsupported,
    #[error(
        "type immutable in place; use data_transformation job (010 rewrite=type_model)"
    )]
    TypeImmutable,
    #[error(
        "incompatible schema change refused in place; use data_transformation job (010 rewrite=incompatible_schema)"
    )]
    IncompatibleSchemaChange,
    /// In-place codec or key rewrite of existing data — use 010 transform instead.
    #[error(
        "in-place {0} of existing data refused; use data_transformation job (010)"
    )]
    InPlaceRewriteRefused(&'static str),
    #[error("not found")]
    NotFound,
    #[error("unsupported storage mode")]
    UnsupportedStorageMode,
    #[error("incomplete descriptor")]
    IncompleteDescriptor,
    /// Vector dimension outside `1..=65536` (020 FR-004/FR-021). Names the field.
    #[error("vector dimension out of range{{field:{field},dims:{dims}}}; constraint dims in 1..=65536")]
    VectorDimensionOutOfRange { field: String, dims: u32 },
    /// In-place vector dimension/metric change refused (020 FR-004); `010` transform.
    #[error(
        "vector {kind} change refused in place{{field:{field}}}; use data_transformation job (010 rewrite=vector_field)"
    )]
    VectorFieldChangeRefused {
        field: String,
        kind: &'static str,
    },
    #[error("{0}")]
    Msg(String),
}
