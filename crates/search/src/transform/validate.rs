//! Transform refusal taxonomy (`T203`; `FR-OS-1503`, `FR-OS-1504`).
//!
//! Three refusals are named rather than generic:
//!
//! * `[transform_unexpressible]` — `pivot`, `latest` or `script` asks for a
//!   pivot/latest transform this build does not express. A copy transform is the
//!   only shape that ships.
//! * `[destination_aliases_source]` — the destination is the source, or resolves
//!   to it through an alias. A copy onto itself would either duplicate every
//!   document or rewrite the source it is reading.
//! * `[checkpoint_conflict]` — the durable checkpoint is ahead of the highest
//!   `_seq_no` the source can now produce (the source was replaced or rolled
//!   back). Resuming from it would silently skip documents.

use serde_json::Value;

use crate::error::SearchError;
use crate::index::IndexEngine;

/// The pivot/latest keys that make a transform unexpressible.
pub const UNEXPRESSIBLE_KEYS: &[&str] = &["pivot", "latest", "script"];

/// Refuse a transform id the catalog cannot key.
pub fn validate_transform_id(id: &str) -> Result<(), SearchError> {
    if id.is_empty() || id.len() > 255 {
        return Err(SearchError::IllegalArgument {
            reason: "a transform id must be 1..=255 bytes".into(),
        });
    }
    if id.starts_with('_') || id.contains('/') || id.contains('\\') {
        return Err(SearchError::IllegalArgument {
            reason: format!("transform id [{id}] must not start with [_] or contain [/]"),
        });
    }
    Ok(())
}

/// Refuse a pivot/latest/script transform by name.
pub fn ensure_expressible(body: &Value) -> Result<(), SearchError> {
    let Some(object) = body.as_object() else {
        return Ok(());
    };
    for key in UNEXPRESSIBLE_KEYS {
        if object.contains_key(*key) {
            return Err(SearchError::UnsupportedOperation {
                clause: "transform_unexpressible".into(),
                detail: format!(
                    "[transform_unexpressible] [{key}] transforms are not expressible in this \
                     build; only a copy transform (source_index → target_index) ships \
                     (FR-OS-1503)"
                ),
            });
        }
    }
    Ok(())
}

/// Refuse a destination that is the source or an alias of it.
pub fn ensure_destination_distinct(
    engine: &IndexEngine,
    source_index: &str,
    target_index: &str,
) -> Result<(), SearchError> {
    if source_index == target_index {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "[destination_aliases_source] transform target [{target_index}] is its own source"
            ),
        });
    }
    let source = engine.index(source_index).map_err(|_| SearchError::IndexNotFound {
        index: source_index.into(),
    })?;
    let source_meta = source.metadata();
    if source_meta.aliases.contains_key(target_index) {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "[destination_aliases_source] transform target [{target_index}] is an alias of \
                 source [{source_index}]"
            ),
        });
    }
    if let Ok(target) = engine.index(target_index) {
        if target.metadata().uuid == source_meta.uuid {
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "[destination_aliases_source] transform target [{target_index}] resolves to \
                     source [{source_index}]"
                ),
            });
        }
    }
    Ok(())
}

/// Refuse to start a transform whose durable checkpoint is ahead of the source.
pub fn ensure_checkpoint_startable(
    engine: &IndexEngine,
    source_index: &str,
    checkpoint: Option<u64>,
) -> Result<(), SearchError> {
    let Some(checkpoint) = checkpoint else {
        return Ok(());
    };
    let highest = engine
        .max_seq_no(source_index)
        .map_err(|_| SearchError::IndexNotFound {
            index: source_index.into(),
        })?;
    if checkpoint > highest {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "[checkpoint_conflict] transform checkpoint [{checkpoint}] is ahead of the \
                 highest source [_seq_no] [{highest}] of [{source_index}]; starting it would \
                 skip documents"
            ),
        });
    }
    Ok(())
}
