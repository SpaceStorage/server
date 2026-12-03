//! Snapshot repositories (`T122`; FR-OS-1314; FR-OS-1909;
//! `contracts/persistence-v1.md` §8).
//!
//! A repository is a named registry row (`ContainerCatalog`, §1 of the spec's
//! metadata location) plus a resolved base directory. This build serves the
//! `fs` repository: the location is absolute, or relative to the engine's
//! `index_root`. An `s3` repository is refused **by name** — the `019` object
//! surface is a protocol-dispatch facade (`crates/handler-s3/src/object_layer.rs`)
//! over `SessionState`/`PlannerEngine`/catalog/authz and exposes no put/get/list
//! library API that `crates/search` could call, so pretending to support S3
//! would mean writing a second object client (FR-OS-1910). The refusal names
//! the repository type and the missing seam, never a generic error.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use super::blocking::{self, SITE_SNAPSHOT_META};
use super::error::StoreError;

/// The repository type this build serves.
pub const FS_REPOSITORY: &str = "fs";

/// One registered snapshot repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repository {
    pub name: String,
    /// The type name as registered (`fs`).
    pub kind: String,
    /// The registration body, returned verbatim by `GET _snapshot/{repo}`.
    pub definition: Value,
    /// The resolved snapshot directory.
    pub base: PathBuf,
}

impl Repository {
    /// The directory one snapshot occupies (`<base>/<snapshot>`).
    pub fn snapshot_dir(&self, snapshot: &str) -> PathBuf {
        self.base.join(snapshot)
    }
}

/// Resolve a repository registration body.
///
/// `index_root` resolves a relative `settings.location`; an absolute location is
/// used as written. An unknown type, a missing location and any setting this
/// build does not honour are refused by name.
pub fn resolve(
    name: &str,
    body: &Value,
    index_root: &Path,
) -> Result<Repository, StoreError> {
    validate_repository_name(name)?;
    let object = body.as_object().ok_or_else(|| StoreError::Store {
        detail: format!("repository [{name}] must be an object with a [type]"),
    })?;
    let kind = object
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| StoreError::Store {
            detail: format!("repository [{name}] has no [type]"),
        })?;
    if kind != FS_REPOSITORY {
        // Every other backend is refused by name with the reason it cannot be
        // served from this crate. `s3` is the documented future backend.
        let detail = if kind == "s3" {
            "the S3 repository needs the `019` object store library API, which is not reachable \
             from crates/search; register an [fs] repository with [settings.location] instead"
        } else {
            "this build serves only the [fs] snapshot repository"
        };
        return Err(StoreError::UnsupportedOperation {
            clause: format!("repository type [{kind}]"),
            detail: detail.to_string(),
        });
    }
    let settings = object
        .get("settings")
        .and_then(Value::as_object)
        .ok_or_else(|| StoreError::Store {
            detail: format!("repository [{name}] has no [settings] object"),
        })?;
    for key in settings.keys() {
        if key != "location" {
            return Err(StoreError::UnsupportedOperation {
                clause: format!("repository setting [{key}]"),
                detail: format!(
                    "the fs repository honours [settings.location] only; [{key}] is refused \
                     rather than ignored"
                ),
            });
        }
    }
    let location = settings
        .get("location")
        .and_then(Value::as_str)
        .filter(|location| !location.trim().is_empty())
        .ok_or_else(|| StoreError::Store {
            detail: format!("repository [{name}] has no [settings.location]"),
        })?;
    let base = Path::new(location);
    let base = if base.is_absolute() {
        base.to_path_buf()
    } else {
        index_root.join(base)
    };
    Ok(Repository {
        name: name.to_string(),
        kind: kind.to_string(),
        definition: body.clone(),
        base,
    })
}

/// A repository name is a registry key, never a path fragment.
pub fn validate_repository_name(name: &str) -> Result<(), StoreError> {
    let invalid = name.is_empty()
        || name.starts_with('_')
        || name.starts_with('-')
        || name.starts_with('+')
        || name
            .chars()
            .any(|ch| matches!(ch, '\\' | '/' | '*' | '?' | '"' | '<' | '>' | '|' | ' ' | ',' | '#' | ':'));
    if invalid {
        return Err(StoreError::Store {
            detail: format!("invalid repository name [{name}]"),
        });
    }
    Ok(())
}

/// A snapshot name is a directory name under the repository base.
pub fn validate_snapshot_name(name: &str) -> Result<(), StoreError> {
    let invalid = name.is_empty()
        || name == "."
        || name == ".."
        || name.starts_with('_')
        || name.starts_with('-')
        || name.starts_with('+')
        || name
            .chars()
            .any(|ch| matches!(ch, '\\' | '/' | '*' | '?' | '"' | '<' | '>' | '|' | ' ' | ',' | '#' | ':'));
    if invalid {
        return Err(StoreError::Store {
            detail: format!("invalid snapshot name [{name}]"),
        });
    }
    Ok(())
}

/// Create the base directory and prove it is writable.
///
/// The probe is a real write through the blocking seam, removed afterwards;
/// `PUT _snapshot/{repo}` therefore reports success only when a snapshot could
/// actually be written there (`verify`).
pub fn verify_writable(repository: &Repository) -> Result<(), StoreError> {
    blocking::create_dir_all(SITE_SNAPSHOT_META, &repository.base)?;
    let probe = repository.base.join(".os-repository-verify");
    blocking::write_atomic(SITE_SNAPSHOT_META, &probe, b"ok\n")?;
    blocking::remove_file(SITE_SNAPSHOT_META, &probe)?;
    Ok(())
}

/// The registration body `GET _snapshot/{repo}` returns.
pub fn definition_json(repository: &Repository) -> Value {
    let mut object = Map::new();
    object.insert("type".into(), Value::String(repository.kind.clone()));
    let settings = repository
        .definition
        .get("settings")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    object.insert("settings".into(), settings);
    Value::Object(object)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    #[test]
    fn an_absolute_location_is_used_and_a_relative_one_sits_under_the_index_root() {
        let dir = tempdir().unwrap();
        let absolute = dir.path().join("snapshots");
        let repo = resolve(
            "primary",
            &json!({"type": "fs", "settings": {"location": absolute.to_str().unwrap()}}),
            dir.path(),
        )
        .unwrap();
        assert_eq!(repo.kind, "fs");
        assert_eq!(repo.base, absolute);
        assert_eq!(repo.snapshot_dir("snap-1"), absolute.join("snap-1"));

        let repo = resolve(
            "relative",
            &json!({"type": "fs", "settings": {"location": "repos/one"}}),
            dir.path(),
        )
        .unwrap();
        assert_eq!(repo.base, dir.path().join("repos/one"));

        verify_writable(&repo).unwrap();
        assert!(repo.base.is_dir());
        assert!(!repo.base.join(".os-repository-verify").exists());
        assert_eq!(
            definition_json(&repo)["settings"]["location"],
            Value::String("repos/one".into())
        );
    }

    #[test]
    fn s3_and_an_unknown_type_are_refused_by_name_with_the_missing_seam() {
        let dir = tempdir().unwrap();
        let error = resolve(
            "bucket",
            &json!({"type": "s3", "settings": {"location": "bucket"}}),
            dir.path(),
        )
        .unwrap_err();
        assert_eq!(error.code(), "unsupported_operation");
        let text = error.to_string();
        assert!(text.contains("repository type [s3]"), "{text}");
        assert!(text.contains("019"), "{text}");

        let error = resolve(
            "foreign",
            &json!({"type": "azure", "settings": {"location": "x"}}),
            dir.path(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("repository type [azure]"));

        let error = resolve(
            "ignored-setting",
            &json!({"type": "fs", "settings": {"location": "x", "compress": true}}),
            dir.path(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("repository setting [compress]"));
    }

    #[test]
    fn names_that_are_path_fragments_are_refused() {
        for name in ["", "../x", "a/b", "_snapshot", "A B", "a*"] {
            assert!(validate_repository_name(name).is_err(), "repo {name}");
            assert!(validate_snapshot_name(name).is_err(), "snapshot {name}");
        }
        assert!(validate_repository_name("primary-1").is_ok());
        assert!(validate_snapshot_name("snap.2026-11-30").is_ok());
    }
}
