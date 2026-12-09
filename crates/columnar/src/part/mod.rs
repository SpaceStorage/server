//! Part metadata and lifecycle (`contracts/part-format.md` §6–§9, §12).
//!
//! A part is immutable once `Durable`: there is no `&mut` accessor and no
//! rewrite entry point. A merge or a flush always writes a new part file with a
//! new `seq`; the old file is only ever read or deleted.

pub mod footer;
pub mod crypto;
pub mod reader;
pub mod rewrite;
pub mod writer;

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::ColumnarError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PartState {
    Writing,
    Durable,
    Obsolete,
}

impl PartState {
    /// The only legal transitions: `Writing → Durable → Obsolete`.
    pub fn transition(self, next: PartState) -> Option<PartState> {
        match (self, next) {
            (PartState::Writing, PartState::Durable) => Some(PartState::Durable),
            (PartState::Durable, PartState::Obsolete) => Some(PartState::Obsolete),
            _ => None,
        }
    }
}

/// One `SSB1` block's location inside a part (`contracts/part-format.md` §8).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mark {
    pub column: u16,
    /// Absolute offset of the `SSB1` header.
    pub offset: u64,
    /// Header + stored payload.
    pub block_len: u32,
    /// Payload length as stored.
    pub compressed_len: u32,
    /// Payload length after decompress/decrypt.
    pub uncompressed_len: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnSummary {
    pub column: u16,
    /// Encoded minimum, or `None` when the domain is not safely orderable.
    pub min: Option<Vec<u8>>,
    pub max: Option<Vec<u8>>,
    /// `false` means "never prune on this column" (`Float64`, missing stats).
    pub present: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GranuleMeta {
    pub granule: u32,
    pub first_row: u64,
    pub rows: u32,
    /// Absolute offset of granule `g`, column 0's `SSB1` header.
    pub data_offset: u64,
    pub marks: Vec<Mark>,
    pub key: Vec<u8>,
    pub summaries: Vec<ColumnSummary>,
}

/// Everything the manifest and `system.parts` need to describe a part.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartMeta {
    pub part_name: String,
    pub table_id: Uuid,
    pub partition_id: String,
    pub level: u8,
    pub seq: u64,
    pub rows: u64,
    pub bytes: u64,
    pub min_key: Option<Vec<u8>>,
    pub max_key: Option<Vec<u8>>,
    pub min_ts: Option<i64>,
    pub max_ts: Option<i64>,
    pub flushed_lsn: u64,
    pub footer_crc32: u32,
    pub granules: Vec<GranuleMeta>,
}

impl PartMeta {
    /// The partition table cell used by pruning: `""` when unpartitioned.
    pub fn partition_cell(&self) -> &str {
        &self.partition_id
    }
}

/// A live part handle. `state` is the lifecycle; the bytes on disk never change
/// once `Durable`.
#[derive(Debug, Clone)]
pub struct Part {
    meta: PartMeta,
    state: PartState,
    path: PathBuf,
}

impl Part {
    /// A part whose bytes are written but not yet referenced by a manifest.
    pub fn writing(meta: PartMeta, path: impl Into<PathBuf>) -> Self {
        Self {
            meta,
            state: PartState::Writing,
            path: path.into(),
        }
    }

    /// Publish the part into a manifest generation (`Writing → Durable`).
    pub fn publish(mut self) -> Result<Self, ColumnarError> {
        self.transition(PartState::Durable)?;
        Ok(self)
    }

    /// Retire a part after a merge/retention replaced it (`Durable → Obsolete`).
    pub fn obsolete(mut self) -> Result<Self, ColumnarError> {
        self.transition(PartState::Obsolete)?;
        Ok(self)
    }

    fn transition(&mut self, next: PartState) -> Result<(), ColumnarError> {
        self.state = self.state.transition(next).ok_or_else(|| ColumnarError::Format {
            what: "part_state".into(),
            detail: format!("{:?} -> {next:?}", self.state),
        })?;
        Ok(())
    }

    pub fn state(&self) -> PartState {
        self.state
    }

    pub fn meta(&self) -> &PartMeta {
        &self.meta
    }

    pub fn path(&self) -> &PathBuf {
        &self.path
    }

    /// True only for a durable part; the immutable read path checks this.
    pub fn is_durable(&self) -> bool {
        self.state == PartState::Durable
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plain::BlockColumn;
    use crate::part::writer::{PartWriteRequest, write_part};
    use spacestorage_query::relational::LiteralValue;
    use spacestorage_types::ValueDomain;
    use std::collections::BTreeMap;

    fn request(seq: u64, rows: u32, value: &str) -> PartWriteRequest {
        let values: Vec<LiteralValue> = (0..rows)
            .map(|_| LiteralValue::String(value.into()))
            .collect();
        let mut columns = BTreeMap::new();
        columns.insert(
            0u16,
            BlockColumn {
                column_id: 0,
                domain: ValueDomain::Utf8,
                plain: crate::plain::encode_column(ValueDomain::Utf8, &values).unwrap(),
                nulls: None,
            },
        );
        PartWriteRequest {
            table_id: Uuid::from_u128(1),
            part_name: format!("0-{seq}.part"),
            partition_id: String::new(),
            level: 0,
            seq,
            schema_version: 1,
            flushed_lsn: seq,
            index_granularity: 8192,
            key_columns: vec![0],
            row_count: rows,
            columns,
            column_codecs: vec![],
            min_ts: None,
            max_ts: None,
        }
    }

    /// T057: a durable part's bytes are never rewritten; a new row set produces
    /// a new file, leaving the original byte-identical.
    #[test]
    fn durable_part_bytes_are_never_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let first_path = dir.path().join("0-1.part");
        let first_meta = write_part(&first_path, &request(1, 3, "a")).unwrap();
        let first_bytes = std::fs::read(&first_path).unwrap();
        let first = Part::writing(first_meta, &first_path).publish().unwrap();
        assert!(first.is_durable());
        assert_eq!(first.state(), PartState::Durable);

        let second_path = dir.path().join("0-2.part");
        let second_meta = write_part(&second_path, &request(2, 3, "b")).unwrap();
        let second = Part::writing(second_meta, &second_path).publish().unwrap();
        assert_ne!(first.meta().seq, second.meta().seq);

        // The first part's bytes did not change when the second was written.
        assert_eq!(std::fs::read(&first_path).unwrap(), first_bytes);
        assert_eq!(first.path(), &first_path);

        // A published part can only move to Obsolete, never back to Writing.
        let obsolete = first.obsolete().unwrap();
        assert_eq!(obsolete.state(), PartState::Obsolete);
        assert!(!obsolete.is_durable());
    }

    /// T028 (kept): only `Writing → Durable → Obsolete` is legal.
    #[test]
    fn part_states_form_the_documented_transition_graph() {
        use PartState::*;
        assert_eq!(Writing.transition(Durable), Some(Durable));
        assert_eq!(Durable.transition(Obsolete), Some(Obsolete));
        for (from, to) in [
            (Writing, Writing),
            (Writing, Obsolete),
            (Durable, Writing),
            (Durable, Durable),
            (Obsolete, Writing),
            (Obsolete, Durable),
            (Obsolete, Obsolete),
        ] {
            assert_eq!(from.transition(to), None, "{from:?} → {to:?}");
        }
    }
}
