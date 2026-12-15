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
    #[error("type immutable in place; use data_transformation job (010 rewrite=type_model)")]
    TypeImmutable,
    #[error(
        "incompatible schema change refused in place; use data_transformation job (010 rewrite=incompatible_schema)"
    )]
    IncompatibleSchemaChange,
    /// In-place codec or key rewrite of existing data — use 010 transform instead.
    #[error("in-place {0} of existing data refused; use data_transformation job (010)")]
    InPlaceRewriteRefused(&'static str),
    #[error("not found")]
    NotFound,
    #[error("unsupported storage mode")]
    UnsupportedStorageMode,
    #[error("incomplete descriptor")]
    IncompleteDescriptor,
    /// Vector dimension outside `1..=65536` (020 FR-004/FR-021). Names the field.
    #[error(
        "vector dimension out of range{{field:{field},dims:{dims}}}; constraint dims in 1..=65536"
    )]
    VectorDimensionOutOfRange { field: String, dims: u32 },
    /// In-place vector dimension/metric change refused (020 FR-004); `010` transform.
    #[error(
        "vector {kind} change refused in place{{field:{field}}}; use data_transformation job (010 rewrite=vector_field)"
    )]
    VectorFieldChangeRefused { field: String, kind: &'static str },
    /// A persistent or hybrid write reached a synchronous entry point (`030`
    /// FR-003). The display string is the stable one the query executor and the
    /// commit contract's `CommitError::CommitRequiresAsync` share.
    #[error("commit_requires_async")]
    CommitRequiresAsync,
    #[error("{0}")]
    Msg(String),
}

#[cfg(test)]
mod tests {
    use super::TypeError;

    /// `030` T012: the refusal string is exact, and adding it moved no other
    /// variant's string.
    #[test]
    fn commit_requires_async_display_is_stable() {
        assert_eq!(
            TypeError::CommitRequiresAsync.to_string(),
            "commit_requires_async"
        );

        let stable = [
            (TypeError::UnknownType, "unknown type"),
            (TypeError::NotCreatable, "not creatable"),
            (TypeError::AlreadyExists, "already exists"),
            (TypeError::SchemaRequired, "schema required"),
            (
                TypeError::MultiActiveUnsupported,
                "multi_active unsupported",
            ),
            (
                TypeError::TypeImmutable,
                "type immutable in place; use data_transformation job (010 rewrite=type_model)",
            ),
            (
                TypeError::IncompatibleSchemaChange,
                "incompatible schema change refused in place; use data_transformation job (010 rewrite=incompatible_schema)",
            ),
            (TypeError::NotFound, "not found"),
            (
                TypeError::UnsupportedStorageMode,
                "unsupported storage mode",
            ),
            (TypeError::IncompleteDescriptor, "incomplete descriptor"),
        ];
        for (err, text) in stable {
            assert_eq!(err.to_string(), text, "display string changed");
        }
    }
}
