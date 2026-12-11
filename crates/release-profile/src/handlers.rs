//! Handler inventories per release profile.
//!
//! `required` is the shared `HC_REQUIRED` list for every profile at or above
//! `handlers-complete`. `cp_only_required` is the **complete-product-only**
//! slice: it exists because `HC_REQUIRED` is shared with `HandlersComplete`,
//! which must keep exactly the same twelve handlers while `CompleteProduct`
//! gains the Prometheus entrypoint (`021` FR-075/R22, T108).
//!
//! The two "eight" numbers in `021` are different constants and must not be
//! confused:
//!
//! * `HC_REQUIRED` has **12** entries (4 non-protocol `admin`, `admin-http`,
//!   `internode`, `replication` plus the 8 protocol handlers);
//! * `DialectProfile::HandlersComplete::protocol_handlers()` has exactly **8**
//!   protocol entrypoints (`crates/compat/src/profile.rs`).

use crate::profile::ReleaseProfile;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandlerBuildSet {
    pub required: &'static [&'static str],
    /// Required only when the build is the complete product (`021` T108). Empty
    /// for every other profile, so `HandlersComplete` stays byte-identical.
    pub cp_only_required: &'static [&'static str],
    pub forbidden: &'static [&'static str],
}

/// The four non-protocol handlers plus the eight protocol handlers. Shared by
/// `HandlersComplete`, `ControlPlaneTenancyAuthz`, `QueryDistributed`,
/// `ObservabilityCatalog`, `MigrationBackup` and `CompleteProduct`; adding a
/// name here would change `HandlersComplete`, so new complete-product-only
/// handlers go to [`CP_ONLY_REQUIRED`] instead (`021` T108).
pub const HC_REQUIRED: &[&str] = &[
    "admin",
    "admin-http",
    "internode",
    "replication",
    "postgresql",
    "redis",
    "cassandra",
    "elasticsearch",
    "clickhouse",
    "clickhouse-http",
    "s3",
    "webdav",
];

/// Handlers that only the complete product requires (`021` T108/T109; `026`
/// T015 appends the MongoDB entrypoint after `prometheus`).
pub const CP_ONLY_REQUIRED: &[&str] = &["prometheus", "mongodb"];

/// The non-complete protocol handlers `FirstBinary` forbids. `prometheus` is
/// appended because the complete-product-only entrypoint must never leak into
/// the first binary (`021` T108/FR-075).
const FIRST_BINARY_FORBIDDEN: &[&str] = &[
    "cassandra",
    "elasticsearch",
    "clickhouse",
    "clickhouse-http",
    "s3",
    "webdav",
    "prometheus",
    "mongodb",
];

impl HandlerBuildSet {
    pub fn for_profile(profile: ReleaseProfile) -> Self {
        match profile {
            ReleaseProfile::FirstBinary => Self {
                required: &[
                    "admin",
                    "admin-http",
                    "internode",
                    "replication",
                    "postgresql",
                    "redis",
                ],
                cp_only_required: &[],
                forbidden: FIRST_BINARY_FORBIDDEN,
            },
            ReleaseProfile::HandlersComplete
            | ReleaseProfile::ControlPlaneTenancyAuthz
            | ReleaseProfile::QueryDistributed
            | ReleaseProfile::ObservabilityCatalog
            | ReleaseProfile::MigrationBackup => Self {
                required: HC_REQUIRED,
                cp_only_required: &[],
                forbidden: &[],
            },
            ReleaseProfile::CompleteProduct => Self {
                required: HC_REQUIRED,
                cp_only_required: CP_ONLY_REQUIRED,
                // syslog is not required until slice 11
                forbidden: &[],
            },
        }
    }

    pub fn is_required(&self, name: &str) -> bool {
        self.required.contains(&name) || self.cp_only_required.contains(&name)
    }

    /// True when `name` is required by the shared list only.
    pub fn is_shared_required(&self, name: &str) -> bool {
        self.required.contains(&name)
    }

    /// True when `name` is required only by the complete-product slice.
    pub fn is_complete_product_only(&self, name: &str) -> bool {
        self.cp_only_required.contains(&name)
    }

    pub fn is_forbidden(&self, name: &str) -> bool {
        self.forbidden.contains(&name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_binary_forbids_cassandra() {
        let set = HandlerBuildSet::for_profile(ReleaseProfile::FirstBinary);
        assert!(set.is_forbidden("cassandra"));
        assert!(set.is_required("postgresql"));
        assert!(set.is_required("redis"));
        assert!(set.is_required("internode"));
    }

    #[test]
    fn handlers_complete_requires_remaining() {
        let set = HandlerBuildSet::for_profile(ReleaseProfile::HandlersComplete);
        assert!(set.is_required("elasticsearch"));
        assert!(set.is_required("clickhouse-http"));
        assert!(!set.is_forbidden("s3"));
    }

    /// T108: `HC_REQUIRED` stays at twelve for `HandlersComplete` and that
    /// profile carries no complete-product-only requirement.
    #[test]
    fn handlers_complete_keeps_the_shared_twelve_and_no_cp_only_slice() {
        let set = HandlerBuildSet::for_profile(ReleaseProfile::HandlersComplete);
        assert_eq!(set.required.len(), 12, "HC_REQUIRED must stay at 12");
        assert_eq!(set.required, HC_REQUIRED);
        assert!(set.cp_only_required.is_empty());
        assert!(!set.is_required("prometheus"));
        assert!(!set.is_required("mongodb"));
    }

    /// T108: only `CompleteProduct` adds `prometheus`, and it does so through
    /// `cp_only_required`, never by widening `HC_REQUIRED`.
    #[test]
    fn complete_product_adds_prometheus_through_the_cp_only_slice() {
        let set = HandlerBuildSet::for_profile(ReleaseProfile::CompleteProduct);
        assert_eq!(set.required, HC_REQUIRED);
        assert_eq!(set.required.len(), 12);
        assert_eq!(set.cp_only_required, ["prometheus", "mongodb"]);
        assert!(set.is_complete_product_only("prometheus"));
        assert!(set.is_required("prometheus"));
        assert!(!set.is_shared_required("prometheus"));
        assert!(!set.is_forbidden("prometheus"));
    }

    /// T108: every intermediate profile keeps the shared twelve and gains no
    /// complete-product-only handler.
    #[test]
    fn intermediate_profiles_are_unchanged() {
        for profile in [
            ReleaseProfile::ControlPlaneTenancyAuthz,
            ReleaseProfile::QueryDistributed,
            ReleaseProfile::ObservabilityCatalog,
            ReleaseProfile::MigrationBackup,
        ] {
            let set = HandlerBuildSet::for_profile(profile);
            assert_eq!(set.required, HC_REQUIRED, "{profile:?}");
            assert!(set.cp_only_required.is_empty(), "{profile:?}");
            assert!(!set.is_required("prometheus"), "{profile:?}");
            assert!(!set.is_required("mongodb"), "{profile:?}");
        }
    }

    /// T108: `FirstBinary` forbids `prometheus` explicitly.
    #[test]
    fn first_binary_forbids_the_prometheus_entrypoint() {
        let set = HandlerBuildSet::for_profile(ReleaseProfile::FirstBinary);
        assert!(set.is_forbidden("prometheus"));
        assert!(!set.is_required("prometheus"));
        assert!(set.cp_only_required.is_empty());
        // `026` T015: the MongoDB entrypoint is forbidden in the first binary.
        assert!(set.is_forbidden("mongodb"));
        assert!(!set.is_required("mongodb"));
        // The six pre-existing non-complete protocol names stay forbidden.
        for name in [
            "cassandra",
            "elasticsearch",
            "clickhouse",
            "clickhouse-http",
            "s3",
            "webdav",
        ] {
            assert!(set.is_forbidden(name), "{name}");
        }
    }
}
