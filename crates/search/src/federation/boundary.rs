//! Named federation boundaries (`T202`; `FR-OS-1507`, `FR-OS-1508`).
//!
//! These plugin surfaces have no native implementation in this build. Each is
//! refused by name together with its capability-matrix row; none returns a
//! fabricated success body. The foreign-endpoint boundary
//! (`[foreign_federation]`) is separate: it lives beside the real SpaceStorage
//! CCS/CCR path in [`super::mod`].

use crate::error::SearchError;

/// The documented boundaries, in the order the matrix lists them.
pub const BOUNDARY_PLUGINS: &[(&str, &str)] = &[
    ("_ml", "OS-D14-008"),
    ("_alerting", "OS-D14-009"),
    ("_anomaly_detection", "OS-D14-010"),
    ("_notifications", "OS-D14-011"),
    ("_asynchronous_search", "OS-D14-012"),
    ("_replication", "OS-D14-013"),
];

/// The capability-matrix row of one boundary plugin.
pub fn row_for_plugin(plugin: &str) -> Option<&'static str> {
    BOUNDARY_PLUGINS
        .iter()
        .find(|(name, _)| *name == plugin)
        .map(|(_, row)| *row)
}

/// The boundary plugin a `_plugins/*` path names, if any.
pub fn plugin_for_segments(segments: &[String]) -> Option<&'static str> {
    if segments.first().map(String::as_str) != Some("_plugins") {
        return None;
    }
    let second = segments.get(1).map(String::as_str)?;
    BOUNDARY_PLUGINS
        .iter()
        .find(|(name, _)| *name == second)
        .map(|(name, _)| *name)
}

/// The matrix row a `_plugins/*` path names, if it is a boundary.
pub fn row_for_segments(segments: &[String]) -> Option<&'static str> {
    plugin_for_segments(segments).and_then(row_for_plugin)
}

/// The named refusal for one boundary plugin.
pub fn refusal(plugin: &str) -> SearchError {
    let row = row_for_plugin(plugin).unwrap_or("OS-D14-002");
    SearchError::UnsupportedOperation {
        clause: format!("plugin_{}", plugin.trim_start_matches('_')),
        detail: format!(
            "[unsupported_plugin] [{plugin}] is a documented boundary of this build and is not \
             implemented; see the capability matrix row {row}"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_boundary_names_its_own_row() {
        let mut rows: Vec<&str> = BOUNDARY_PLUGINS.iter().map(|(_, row)| *row).collect();
        let total = rows.len();
        rows.sort_unstable();
        rows.dedup();
        assert_eq!(rows.len(), total, "two boundaries share one row");
        assert_eq!(BOUNDARY_PLUGINS.len(), 6);
    }

    #[test]
    fn a_boundary_path_resolves_to_its_row_and_refusal() {
        let segments: Vec<String> = ["_plugins", "_ml", "models"]
            .iter()
            .map(|part| (*part).to_string())
            .collect();
        assert_eq!(row_for_segments(&segments), Some("OS-D14-008"));
        let error = refusal("_ml");
        assert!(error.to_string().contains("[unsupported_plugin]"));
        assert!(error.to_string().contains("OS-D14-008"));
    }
}
