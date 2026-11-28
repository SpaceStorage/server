//! The 020 vector engine is a complete-product capability (FR-134; research R29).
//!
//! The in-process engine and its dialect surfaces (`_knn_search`, `SS.*`) are
//! wired only for `CompleteProduct`. The first binary links no vector engine and
//! listens on no vector surface, so `016`/`017` stay exactly as shipped.

use crate::profile::ReleaseProfile;

/// Whether the in-process vector engine is linked/wired for `profile`.
///
/// `false` for [`ReleaseProfile::FirstBinary`] — the engine is never linked into
/// the first binary and no dialect listens on a vector surface there (FR-134).
pub fn vector_engine_linked(profile: ReleaseProfile) -> bool {
    !matches!(profile, ReleaseProfile::FirstBinary)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// T109 (FR-134; research R29): the vector engine stays out of `FirstBinary`.
    #[test]
    fn vector_engine_is_not_linked_into_first_binary() {
        assert!(!vector_engine_linked(ReleaseProfile::FirstBinary));
        assert!(vector_engine_linked(ReleaseProfile::CompleteProduct));
        assert!(vector_engine_linked(ReleaseProfile::HandlersComplete));
    }

    /// The first binary's required creatable L3 set and handler build set carry
    /// no vector type or surface.
    #[test]
    fn first_binary_carries_no_vector_surface() {
        let types = crate::types::TypeRequirement::for_profile(ReleaseProfile::FirstBinary);
        assert!(
            !types
                .required_creatable_l3
                .iter()
                .any(|t| t.to_ascii_lowercase().contains("vector")),
            "{:?}",
            types.required_creatable_l3
        );
        let handlers = crate::handlers::HandlerBuildSet::for_profile(ReleaseProfile::FirstBinary);
        assert!(!handlers.required.iter().any(|h| h.contains("vector")));
        assert!(!handlers.forbidden.iter().any(|h| h.contains("vector")));
    }
}
