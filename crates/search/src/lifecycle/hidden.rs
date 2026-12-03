//! Hidden-index handling and honest `expand_wildcards` (`T159`;
//! FR-OS-1010, 213).
//!
//! An index is hidden when its metadata says so or when its name starts with
//! `.` (the documented convention). `expand_wildcards` decides whether hidden
//! and/or closed indices are part of a wildcard expansion; an explicitly named
//! index always resolves, exactly as the rest of the engine does.

use crate::index::resolve::{ExpandOptions, ExpandWildcards};
use crate::index::IndexEngine;
use crate::SearchError;

/// Whether one index is hidden.
pub fn is_hidden(engine: &IndexEngine, name: &str) -> bool {
    engine
        .index(name)
        .map(|handle| handle.metadata().hidden || name.starts_with('.'))
        .unwrap_or_else(|_| name.starts_with('.'))
}

/// The names visible under the supplied flags, in engine order.
pub fn visible_names(engine: &IndexEngine, flags: ExpandWildcards) -> Vec<String> {
    engine
        .index_names()
        .into_iter()
        .filter(|name| {
            let handle = match engine.index(name) {
                Ok(handle) => handle,
                Err(_) => return false,
            };
            let metadata = handle.metadata();
            let state_ok = match metadata.state {
                crate::index::IndexState::Open => flags.open,
                crate::index::IndexState::Closed => flags.closed,
            };
            let hidden_ok = !(metadata.hidden || name.starts_with('.')) || flags.hidden;
            state_ok && hidden_ok
        })
        .collect()
}

/// Resolve one expression with explicit `expand_wildcards` semantics.
pub fn expand(
    engine: &IndexEngine,
    expression: &str,
    flags: ExpandWildcards,
) -> Result<Vec<String>, SearchError> {
    engine.resolve_names(
        expression,
        ExpandOptions {
            expand_wildcards: flags,
            ignore_unavailable: false,
            allow_no_indices: false,
        },
    )
}

/// Parse the `expand_wildcards` parameter with the documented default (`open`).
pub fn parse_expand(raw: Option<&str>) -> Result<ExpandWildcards, SearchError> {
    match raw {
        Some(raw) => ExpandWildcards::parse(raw),
        None => Ok(ExpandWildcards::OPEN),
    }
}
