//! Named columnar refusals (`025`).
//!
//! Every failure carries the ClickHouse error code the wire layer reports
//! (`contracts/wire-refusals.md` §2) plus a stable machine name, so a test can
//! assert a code instead of parsing prose. A quarantine is a *named* format
//! failure attached to a part; it is never a best-effort read.

use std::fmt;

use thiserror::Error;

/// Why a part, footer, manifest or WAL record could not be trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuarantineReason {
    BadMagic,
    BadCrc,
    BadVersion,
    BadOffsets,
    SchemaMismatch,
    UnknownEncoding,
    BadRows,
    BadLength,
}

impl QuarantineReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BadMagic => "bad_magic",
            Self::BadCrc => "bad_crc",
            Self::BadVersion => "bad_version",
            Self::BadOffsets => "bad_offsets",
            Self::SchemaMismatch => "schema_mismatch",
            Self::UnknownEncoding => "unknown_encoding",
            Self::BadRows => "bad_rows",
            Self::BadLength => "bad_length",
        }
    }
}

impl fmt::Display for QuarantineReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A columnar failure. The `code()` values are the ClickHouse codes from
/// `contracts/wire-refusals.md`: `36` bad argument, `48` not implemented,
/// `53` type mismatch, `60` unknown table, `62` syntax, `241` memory limit.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ColumnarError {
    /// A durable artifact failed validation and must be quarantined.
    #[error("quarantine{{part:{part},reason:{reason}}}")]
    Quarantine {
        part: String,
        reason: QuarantineReason,
        detail: String,
    },
    /// The artifact is structurally valid but the operation cannot continue.
    #[error("format{{what:{what},detail:{detail}}}")]
    Format { what: String, detail: String },
    /// Memory budget (memtable, sort, block) exceeded: ClickHouse `241`.
    #[error("memory_limit_exceeded{{what:{what},observed:{observed},limit:{limit}}}")]
    Quota {
        what: String,
        observed: u64,
        limit: u64,
    },
    /// A named refusal with the ClickHouse code the wire layer reports.
    #[error("refused{{code:{code},name:{name},detail:{detail}}}")]
    Refused {
        code: u16,
        name: &'static str,
        detail: String,
    },
    /// Local IO failed.
    #[error("io: {0}")]
    Io(String),
    /// The drive is full (`243`, `contracts/wire-refusals.md` §2). A full drive
    /// is not a generic failure: it keeps its own kind from the WAL
    /// (`StorageError::DiskFull`) and from a part write
    /// (`std::io::ErrorKind::StorageFull`) so the wire reports `243`
    /// `NOT_ENOUGH_SPACE` instead of collapsing to `1000` (`T250`).
    #[error("not_enough_space{{detail:{detail}}}")]
    NotEnoughSpace { detail: String },
    /// The durable WAL returned an error.
    #[error("storage: {0}")]
    Storage(String),
    /// The statement was cancelled.
    #[error("cancelled")]
    Cancelled,
    /// `025` T217: a durable artifact was written by a newer product version
    /// than this build understands. Reading it would reinterpret bytes of an
    /// unknown layout, so the table is refused by name instead of quarantined
    /// and silently rebuilt (an upgrade is an operator decision, not a repair).
    #[error("incompatible_format_version{{artifact:{artifact},found:{found},supported:{supported}}}")]
    FutureVersion {
        artifact: String,
        found: u16,
        supported: u16,
    },
}

impl ColumnarError {
    pub fn quarantine(part: impl Into<String>, reason: QuarantineReason, detail: impl Into<String>) -> Self {
        Self::Quarantine {
            part: part.into(),
            reason,
            detail: detail.into(),
        }
    }

    pub fn quota(what: impl Into<String>, observed: u64, limit: u64) -> Self {
        Self::Quota {
            what: what.into(),
            observed,
            limit,
        }
    }

    pub fn refused(code: u16, name: &'static str, detail: impl Into<String>) -> Self {
        Self::Refused {
            code,
            name,
            detail: detail.into(),
        }
    }

    /// Bad argument (`36`).
    pub fn bad_argument(name: &'static str, detail: impl Into<String>) -> Self {
        Self::refused(36, name, detail)
    }

    /// Not implemented in W1 (`48`).
    pub fn not_implemented(name: &'static str, detail: impl Into<String>) -> Self {
        Self::refused(48, name, detail)
    }

    /// Type mismatch (`53`).
    pub fn type_mismatch(name: &'static str, detail: impl Into<String>) -> Self {
        Self::refused(53, name, detail)
    }

    /// Unknown table (`60`).
    pub fn unknown_table(detail: impl Into<String>) -> Self {
        Self::refused(60, "unknown_table", detail)
    }

    /// `025` T217: a durable artifact declares a version this build cannot
    /// read. `artifact` names the file (part, manifest, WAL, sidecar), so the
    /// refusal is diagnosable without a debug dump.
    pub fn future_version(artifact: impl Into<String>, found: u16, supported: u16) -> Self {
        Self::FutureVersion {
            artifact: artifact.into(),
            found,
            supported,
        }
    }

    /// `025` T217: whether this failure is a forward-version incompatibility.
    /// Boot must refuse the table for these; a corrupt artifact keeps its
    /// quarantine-and-rebuild path.
    pub fn is_future_version(&self) -> bool {
        matches!(self, Self::FutureVersion { .. })
    }

    /// The ClickHouse error code this failure reports.
    pub fn code(&self) -> u16 {
        match self {
            Self::Quota { .. } => 241,
            Self::Refused { code, .. } => *code,
            Self::NotEnoughSpace { .. } => 243,
            Self::Quarantine { .. } | Self::Format { .. } | Self::Io(_) | Self::Storage(_) => 1000,
            Self::Cancelled => 1000,
            // An upgrade refusal is a real, named refusal of the table (`48`).
            Self::FutureVersion { .. } => 48,
        }
    }

    /// The stable machine name for conformance assertions.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Quarantine { .. } => "quarantine",
            Self::Format { .. } => "format",
            Self::Quota { .. } => "memory_limit_exceeded",
            Self::Refused { name, .. } => name,
            Self::Io(_) => "io",
            Self::NotEnoughSpace { .. } => "not_enough_space",
            Self::Storage(_) => "storage",
            Self::Cancelled => "cancelled",
            Self::FutureVersion { .. } => "incompatible_format_version",
        }
    }

    /// The quarantine reason, when this failure is one.
    pub fn quarantine_reason(&self) -> Option<QuarantineReason> {
        match self {
            Self::Quarantine { reason, .. } => Some(*reason),
            _ => None,
        }
    }
}

impl From<std::io::Error> for ColumnarError {
    /// A full drive keeps its kind (`243 NOT_ENOUGH_SPACE`); every other IO
    /// failure is a generic `1000` (`T250`).
    fn from(error: std::io::Error) -> Self {
        if error.kind() == std::io::ErrorKind::StorageFull {
            return Self::NotEnoughSpace {
                detail: error.to_string(),
            };
        }
        Self::Io(error.to_string())
    }
}

impl From<spacestorage_storage::StorageError> for ColumnarError {
    /// `StorageError::DiskFull` is the WAL's disk-full signal and must survive
    /// the columnar layer as `243` (`T250`).
    fn from(error: spacestorage_storage::StorageError) -> Self {
        match error {
            spacestorage_storage::StorageError::DiskFull { drive_id } => Self::NotEnoughSpace {
                detail: format!("disk full on drive {drive_id}"),
            },
            other => Self::Storage(other.to_string()),
        }
    }
}

impl From<ColumnarError> for spacestorage_query::ExecError {
    /// The plan/executor boundary does not know ClickHouse codes; the handler
    /// bridge maps them. This conversion keeps the code and name in the message
    /// so nothing is silently downgraded to a generic failure.
    fn from(error: ColumnarError) -> Self {
        Self::Msg(format!(
            "clickhouse_code={} name={} detail={}",
            error.code(),
            error.name(),
            error
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusal_codes_match_the_wire_contract() {
        assert_eq!(ColumnarError::bad_argument("x", "y").code(), 36);
        assert_eq!(ColumnarError::not_implemented("x", "y").code(), 48);
        assert_eq!(ColumnarError::type_mismatch("x", "y").code(), 53);
        assert_eq!(ColumnarError::unknown_table("x").code(), 60);
        assert_eq!(ColumnarError::quota("memtable", 10, 5).code(), 241);
        assert_eq!(
            ColumnarError::quarantine("p", QuarantineReason::BadCrc, "x").name(),
            "quarantine"
        );
    }

    /// `T250`: a full drive keeps its kind through the columnar layer. The WAL
    /// emits `StorageError::DiskFull`, a part write emits
    /// `std::io::ErrorKind::StorageFull`; both are `243 NOT_ENOUGH_SPACE`, never
    /// the generic `1000`.
    #[test]
    fn disk_full_preserves_243_not_enough_space() {
        let wal = ColumnarError::from(spacestorage_storage::StorageError::DiskFull {
            drive_id: "columnar".into(),
        });
        assert_eq!(wal.code(), 243, "{wal}");
        assert_eq!(wal.name(), "not_enough_space");

        let part = ColumnarError::from(std::io::Error::new(
            std::io::ErrorKind::StorageFull,
            "no space left on device",
        ));
        assert_eq!(part.code(), 243, "{part}");
        assert_eq!(part.name(), "not_enough_space");

        // A non-full IO error stays generic; the disk-full arm is not a blanket
        // reclassification of every IO failure.
        let other = ColumnarError::from(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "denied",
        ));
        assert_eq!(other.code(), 1000);

        let wire: spacestorage_query::ExecError = wal.into();
        assert!(
            wire.to_string()
                .starts_with("clickhouse_code=243 name=not_enough_space"),
            "{wire}"
        );
    }
}
