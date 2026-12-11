//! Dialect profiles — FirstBinary ⊂ HandlersComplete ⊂ CompleteProduct.
//! Never brand a profile as "v1".

use serde::{Deserialize, Serialize};

/// Compatibility dialect compiled from the release profile / Cargo features.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum DialectProfile {
    FirstBinary,
    HandlersComplete,
    CompleteProduct,
}

impl DialectProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FirstBinary => "first-binary",
            Self::HandlersComplete => "handlers-complete",
            Self::CompleteProduct => "complete-product",
        }
    }

    /// Subset relation: `self` is a subset of (or equal to) `other`.
    pub fn is_subset_of(self, other: Self) -> bool {
        self <= other
    }

    /// Handlers present for this profile (protocol entrypoints only).
    ///
    /// `HandlersComplete` keeps exactly its eight vendored entrypoints;
    /// `CompleteProduct` diverges by adding `prometheus` (`021` T109/FR-075)
    /// and then `mongodb` (`026` T016).
    /// The two arms are intentionally separate lists, not one shared tuple, so
    /// the complete-product-only handler can never leak into
    /// `handlers-complete`; `is_subset_of` still holds because the ten are the
    /// eight plus `prometheus` plus `mongodb`.
    pub fn protocol_handlers(self) -> &'static [&'static str] {
        const HANDLERS_COMPLETE: &[&str] = &[
            "postgresql",
            "redis",
            "cassandra",
            "elasticsearch",
            "clickhouse",
            "clickhouse-http",
            "s3",
            "webdav",
        ];
        const COMPLETE_PRODUCT: &[&str] = &[
            "postgresql",
            "redis",
            "cassandra",
            "elasticsearch",
            "clickhouse",
            "clickhouse-http",
            "s3",
            "webdav",
            "prometheus",
            "mongodb",
        ];
        match self {
            Self::FirstBinary => &["postgresql", "redis"],
            Self::HandlersComplete => HANDLERS_COMPLETE,
            Self::CompleteProduct => COMPLETE_PRODUCT,
        }
    }

    /// True when an entrypoint handler name is allowed in this profile.
    pub fn allows_handler(self, name: &str) -> bool {
        match name {
            "admin" | "admin-http" | "internode" | "replication" => true,
            other => self.protocol_handlers().contains(&other),
        }
    }
}

/// Default / compile-time profile for the first-binary build (slices 1–5).
///
/// Mapping (016 / release-profile):
/// - `first-binary` → [`DialectProfile::FirstBinary`]
/// - `handlers-complete` → [`DialectProfile::HandlersComplete`]
/// - `query-distributed` / complete-product → [`DialectProfile::CompleteProduct`]
pub fn active_profile() -> DialectProfile {
    // Feature flags are owned by the binary / release-profile crate; this
    // library defaults to FirstBinary. Callers override via explicit profile.
    DialectProfile::FirstBinary
}

/// Map a release-profile string (`first-binary`, `handlers-complete`,
/// `complete-product`, `query-distributed`) onto a dialect profile.
pub fn profile_from_release(name: &str) -> Option<DialectProfile> {
    match name {
        "first-binary" => Some(DialectProfile::FirstBinary),
        "handlers-complete" => Some(DialectProfile::HandlersComplete),
        "complete-product" | "query-distributed" => Some(DialectProfile::CompleteProduct),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subset_order() {
        assert!(DialectProfile::FirstBinary.is_subset_of(DialectProfile::HandlersComplete));
        assert!(DialectProfile::HandlersComplete.is_subset_of(DialectProfile::CompleteProduct));
        assert!(!DialectProfile::CompleteProduct.is_subset_of(DialectProfile::FirstBinary));
    }

    #[test]
    fn never_named_v1() {
        for p in [
            DialectProfile::FirstBinary,
            DialectProfile::HandlersComplete,
            DialectProfile::CompleteProduct,
        ] {
            assert!(!p.as_str().contains('v'));
            assert_ne!(p.as_str(), "v1");
        }
    }

    #[test]
    fn fb_forbids_elasticsearch() {
        assert!(!DialectProfile::FirstBinary.allows_handler("elasticsearch"));
        assert!(DialectProfile::FirstBinary.allows_handler("postgresql"));
        assert!(DialectProfile::HandlersComplete.allows_handler("elasticsearch"));
    }

    /// T109/T016: the two arms diverge — `HandlersComplete` keeps exactly
    /// eight, `CompleteProduct` returns those same eight plus `prometheus` and
    /// then `mongodb`.
    #[test]
    fn complete_product_adds_prometheus_and_mongodb_to_the_eight_protocol_handlers() {
        let hc = DialectProfile::HandlersComplete.protocol_handlers();
        let cp = DialectProfile::CompleteProduct.protocol_handlers();
        assert_eq!(hc.len(), 8, "HandlersComplete keeps exactly its 8");
        assert_eq!(
            cp.len(),
            10,
            "CompleteProduct has the same 8 plus prometheus and mongodb"
        );
        assert_eq!(&cp[..8], hc, "the first eight must not be reordered");
        assert_eq!(cp[8], "prometheus");
        assert_eq!(cp[9], "mongodb");
        assert!(!hc.contains(&"prometheus"));
        assert!(!hc.contains(&"mongodb"));
        assert!(hc.iter().all(|name| cp.contains(name)));
    }

    #[test]
    fn prometheus_is_additive_and_first_binary_forbids_it() {
        assert!(!DialectProfile::FirstBinary.allows_handler("prometheus"));
        assert!(!DialectProfile::HandlersComplete.allows_handler("prometheus"));
        assert!(DialectProfile::CompleteProduct.allows_handler("prometheus"));
        assert!(!DialectProfile::FirstBinary.allows_handler("mongodb"));
        assert!(!DialectProfile::HandlersComplete.allows_handler("mongodb"));
        assert!(DialectProfile::CompleteProduct.allows_handler("mongodb"));
        // The subset relation survives the split.
        assert!(DialectProfile::HandlersComplete.is_subset_of(DialectProfile::CompleteProduct));
        assert!(!DialectProfile::CompleteProduct.is_subset_of(DialectProfile::HandlersComplete));
    }
}
