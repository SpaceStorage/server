//! Dialect surface constants: the advertised version band, the header set and
//! the vendor media types (`FR-OS-012`, `FR-OS-101`, `FR-OS-107`).
//!
//! The band is configuration, never a hardcoded release: the handler reports
//! `version.distribution`/`version.number` from [`VersionBand`], and there is
//! deliberately no `lucene_version` field because the engine is not Lucene.

/// The vendor media type the OpenSearch/Elasticsearch clients send.
pub const VENDOR_JSON: &str = "application/vnd.opensearch+json";
/// The plain JSON media type.
pub const JSON: &str = "application/json";
/// The NDJSON media type used by `_bulk` and `_msearch`.
pub const NDJSON: &str = "application/x-ndjson";
/// The product header every response carries (`FR-OS-102`).
pub const PRODUCT_HEADER: &str = "X-Elastic-Product";
/// The opaque-request-id header echoed back (`FR-OS-106`).
pub const OPAQUE_ID_HEADER: &str = "X-Opaque-Id";

/// The configured version band the info/root route reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionBand {
    /// `version.distribution`, e.g. `opensearch` or `elasticsearch`.
    pub distribution: String,
    /// `version.number`, e.g. `2.11.0`.
    pub number: String,
    /// `version.build_flavor`, e.g. `default`.
    pub build_flavor: String,
}

impl Default for VersionBand {
    fn default() -> Self {
        Self {
            distribution: "opensearch".into(),
            number: "2.11.0".into(),
            build_flavor: "default".into(),
        }
    }
}

impl VersionBand {
    /// A band with an explicit distribution and number.
    pub fn new(distribution: impl Into<String>, number: impl Into<String>) -> Self {
        Self {
            distribution: distribution.into(),
            number: number.into(),
            build_flavor: "default".into(),
        }
    }

    /// The `version` object of `GET /`, without any invented `lucene_version`.
    pub fn version_object(&self) -> serde_json::Value {
        serde_json::json!({
            "distribution": self.distribution,
            "number": self.number,
            "build_flavor": self.build_flavor,
        })
    }

    /// True when the declared band looks like a Distribution/Number pair.
    pub fn is_valid(&self) -> bool {
        !self.distribution.is_empty() && !self.number.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_band_is_valid_and_reports_no_lucene_version() {
        let band = VersionBand::default();
        assert!(band.is_valid());
        let version = band.version_object();
        assert_eq!(version["distribution"], "opensearch");
        assert_eq!(version["number"], "2.11.0");
        assert!(version.get("lucene_version").is_none());
    }

    #[test]
    fn configured_band_wins_over_the_default() {
        let band = VersionBand::new("elasticsearch", "8.15.0");
        assert_eq!(band.version_object()["number"], "8.15.0");
        assert!(!VersionBand::new("", "8.15.0").is_valid());
    }
}
