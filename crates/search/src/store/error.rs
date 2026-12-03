//! Store-level refusals (`T039`–`T043`; `contracts/persistence-v1.md` §10).
//!
//! Every condition the persistence contract names has one variant here, with the
//! exact wire code the `_cluster/health` and `_recovery` responses carry. A
//! segment-level fault is carried through [`SegmentError`] rather than
//! flattened, so a caller can still see `unsupported_segment_version` versus
//! `corrupt_segment_exception`.

use std::fmt;

use crate::seg::SegmentError;

/// A shard-persistence refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    /// The shard directory exists but `manifest.json` does not. Never guessed.
    ManifestMissing { path: String },
    /// `manifest.json` does not parse or fails validation.
    ManifestCorrupt { path: String, detail: String },
    /// A segment listed in the manifest is absent on disk.
    SegmentMissing { segment: String, path: String },
    /// A `.del` file exists but is not a valid roaring bitmap.
    DeleteDeltaCorrupt { path: String, detail: String },
    /// A WAL payload names a record magic/version/op this build does not know.
    RecordRefused {
        magic: String,
        version: u16,
        op: u8,
    },
    /// The WAL subsystem refused an append or replay.
    Wal { detail: String },
    /// The blocking seam refused an IO.
    Io { site: &'static str, detail: String },
    /// A segment fault, carried unflattened.
    Segment(SegmentError),
    /// A durable write was attempted on a volatile store.
    Volatile { shard: u32 },
    /// An operation this build refuses by name (a repository type or setting
    /// that is not reachable from this crate, `FR-OS-1314`/`FR-OS-1910`).
    UnsupportedOperation { clause: String, detail: String },
    /// A structural store invariant was violated.
    Store { detail: String },
}

impl StoreError {
    /// The stable wire error code (`contracts/persistence-v1.md` §10).
    pub fn code(&self) -> &'static str {
        match self {
            Self::ManifestMissing { .. } => "manifest_missing",
            Self::ManifestCorrupt { .. } => "manifest_corrupt",
            Self::SegmentMissing { .. } => "segment_missing",
            Self::DeleteDeltaCorrupt { .. } => "delete_delta_corrupt",
            Self::RecordRefused { .. } => "illegal_argument_exception",
            Self::Wal { .. } => "translog_exception",
            Self::Io { .. } => "storage_io_exception",
            Self::Segment(error) => error.code(),
            Self::Volatile { .. } => "cluster_block_exception",
            Self::UnsupportedOperation { .. } => "unsupported_operation",
            Self::Store { .. } => "storage_state_exception",
        }
    }

    /// Whether this refusal leaves the shard `red` rather than `active`.
    pub fn shard_red(&self) -> bool {
        matches!(
            self,
            Self::ManifestMissing { .. }
                | Self::ManifestCorrupt { .. }
                | Self::SegmentMissing { .. }
                | Self::DeleteDeltaCorrupt { .. }
                | Self::Segment(_)
        )
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ManifestMissing { path } => {
                write!(f, "manifest_missing: path={path}")
            }
            Self::ManifestCorrupt { path, detail } => {
                write!(f, "manifest_corrupt: path={path} detail={detail}")
            }
            Self::SegmentMissing { segment, path } => {
                write!(f, "segment_missing: segment={segment} path={path}")
            }
            Self::DeleteDeltaCorrupt { path, detail } => {
                write!(f, "delete_delta_corrupt: path={path} detail={detail}")
            }
            Self::RecordRefused { magic, version, op } => write!(
                f,
                "record_refused: magic={magic} version={version} op={op}"
            ),
            Self::Wal { detail } => write!(f, "translog_exception: {detail}"),
            Self::Io { site, detail } => {
                write!(f, "storage_io_exception: site={site} detail={detail}")
            }
            Self::Segment(error) => write!(f, "{error}"),
            Self::Volatile { shard } => {
                write!(f, "cluster_block_exception: shard={shard} is volatile")
            }
            Self::UnsupportedOperation { clause, detail } => {
                write!(f, "unsupported_operation: [{clause}] {detail}")
            }
            Self::Store { detail } => write!(f, "storage_state_exception: {detail}"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<SegmentError> for StoreError {
    fn from(error: SegmentError) -> Self {
        Self::Segment(error)
    }
}

impl From<super::blocking::BlockingError> for StoreError {
    fn from(error: super::blocking::BlockingError) -> Self {
        Self::Io {
            site: error.site,
            detail: error.detail,
        }
    }
}

impl From<spacestorage_storage::StorageError> for StoreError {
    fn from(error: spacestorage_storage::StorageError) -> Self {
        Self::Wal {
            detail: error.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_condition_has_its_contract_code() {
        assert_eq!(
            StoreError::ManifestMissing {
                path: "/x/manifest.json".into()
            }
            .code(),
            "manifest_missing"
        );
        assert_eq!(
            StoreError::SegmentMissing {
                segment: "abc".into(),
                path: "/x/seg/abc.seg".into()
            }
            .code(),
            "segment_missing"
        );
        assert_eq!(
            StoreError::DeleteDeltaCorrupt {
                path: "/x/deletes/abc.del".into(),
                detail: "short".into()
            }
            .code(),
            "delete_delta_corrupt"
        );
        assert_eq!(
            StoreError::RecordRefused {
                magic: "OSX1".into(),
                version: 9,
                op: 1
            }
            .code(),
            "illegal_argument_exception"
        );
        assert_eq!(
            StoreError::UnsupportedOperation {
                clause: "repository type [s3]".into(),
                detail: "no object seam".into()
            }
            .code(),
            "unsupported_operation"
        );
    }

    #[test]
    fn red_conditions_are_exactly_the_recovery_failures() {
        assert!(StoreError::ManifestMissing { path: "p".into() }.shard_red());
        assert!(StoreError::SegmentMissing {
            segment: "s".into(),
            path: "p".into()
        }
        .shard_red());
        assert!(!StoreError::RecordRefused {
            magic: "OSX1".into(),
            version: 1,
            op: 9
        }
        .shard_red());
    }

    #[test]
    fn a_segment_refusal_keeps_its_own_code() {
        let error = StoreError::Segment(SegmentError::SegmentVersionRefused {
            found: 2,
            supported: 1,
        });
        assert_eq!(error.code(), "unsupported_segment_version");
        assert!(error.to_string().contains("unsupported_segment_version"));
    }
}
