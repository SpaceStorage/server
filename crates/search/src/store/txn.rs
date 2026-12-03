//! `SearchTxn` / `SearchMarker` payloads over `storage::wal` (`T042`;
//! `contracts/persistence-v1.md` §3).
//!
//! The search layer adds **no** log format: a transaction is a `WalRecord`
//! payload with magic `OSX1`, a marker is one with magic `OSM1`, and the WAL's
//! framing, `crc32`, `lsn`, group commit and fsync stay in `crates/storage`.
//! Append goes through [`DriveWal::append_durable`] (async) or
//! [`DriveWal::append_durable_blocking`] (off-worker, inside the seam), and the
//! `SyncMode` is the WAL's own value. A `_bulk` uses the additive
//! [`DriveWal::append_pending`] / [`DriveWal::flush_pending`] pair instead, so a
//! whole request pays one flush (`append_txn_pending`).
//!
//! A payload whose magic, version or op byte this build does not know is
//! refused by name ([`StoreError::RecordRefused`]) instead of being skipped.

use std::fmt;

use uuid::Uuid;

use spacestorage_storage::{
    AckKind, DriveWal, DurableAck, PendingRecord, SyncMode, WalRecord, WalRecordType,
};

use super::blocking;
use super::error::StoreError;

/// The transaction payload magic.
pub const TXN_MAGIC: [u8; 4] = *b"OSX1";
/// The marker payload magic.
pub const MARKER_MAGIC: [u8; 4] = *b"OSM1";
/// The payload format version this build writes.
pub const PAYLOAD_VERSION: u16 = 1;

/// `SearchTxn::flags` bit that says a `_source` body is present.
pub const FLAG_HAS_SOURCE: u16 = 0x0001;
/// `SearchTxn::flags` bit that says a routing value is present.
pub const FLAG_HAS_ROUTING: u16 = 0x0002;
/// `SearchTxn::flags` bit that says `if_seq_no`/`if_primary_term` are present.
pub const FLAG_HAS_IF_SEQ: u16 = 0x0004;
/// `SearchTxn::flags` bit that says an ingest pipeline name is present.
pub const FLAG_HAS_PIPELINE: u16 = 0x0008;

/// The document operation a [`SearchTxn`] carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum SearchOp {
    /// `PUT /{index}/_doc/{id}` with a source.
    Index = 1,
    /// `PUT …/_create/{id}`; a conflict is an error.
    Create = 2,
    /// `POST …/_update/{id}`.
    Update = 3,
    /// `DELETE …/_doc/{id}`.
    Delete = 4,
}

impl SearchOp {
    /// The wire byte.
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    /// Parse the on-disk byte, naming a value this build does not know.
    pub fn from_u8(op: u8) -> Result<Self, StoreError> {
        match op {
            1 => Ok(Self::Index),
            2 => Ok(Self::Create),
            3 => Ok(Self::Update),
            4 => Ok(Self::Delete),
            other => Err(StoreError::RecordRefused {
                magic: String::from_utf8_lossy(&TXN_MAGIC).into_owned(),
                version: PAYLOAD_VERSION,
                op: other,
            }),
        }
    }

    /// The WAL record type this op maps to (`persistence-v1` §3.1).
    pub fn record_type(self) -> WalRecordType {
        match self {
            Self::Delete => WalRecordType::Delete,
            Self::Index | Self::Create | Self::Update => WalRecordType::Put,
        }
    }

    /// Whether the op carries a `_source` body.
    pub fn has_source(self) -> bool {
        self != Self::Delete
    }
}

impl fmt::Display for SearchOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Index => "index",
            Self::Create => "create",
            Self::Update => "update",
            Self::Delete => "delete",
        })
    }
}

/// One document operation as it lives in the translog (`persistence-v1` §3.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchTxn {
    /// Index / create / update / delete.
    pub op: SearchOp,
    /// The sequence number allocated for this operation.
    pub seq_no: u64,
    /// The primary term in which the operation was accepted.
    pub primary_term: u64,
    /// `_version` value stored with the document.
    pub version_field: u64,
    /// The mapping generation at write time.
    pub mapping_gen: u64,
    /// The client's document id.
    pub doc_id: String,
    /// Optional routing value.
    pub routing: Option<String>,
    /// Optional optimistic-concurrency precondition.
    pub if_seq_no: Option<u64>,
    /// Optional optimistic-concurrency precondition.
    pub if_primary_term: Option<u64>,
    /// Optional ingest pipeline name.
    pub pipeline: Option<String>,
    /// The `_source` bytes, verbatim, or `None` for a delete.
    pub source: Option<Vec<u8>>,
}

impl SearchTxn {
    /// A minimal transaction with no source and no optional fields.
    pub fn new(op: SearchOp, doc_id: impl Into<String>, seq_no: u64, primary_term: u64) -> Self {
        Self {
            op,
            seq_no,
            primary_term,
            version_field: 1,
            mapping_gen: 0,
            doc_id: doc_id.into(),
            routing: None,
            if_seq_no: None,
            if_primary_term: None,
            pipeline: None,
            source: None,
        }
    }

    /// An index transaction with a source body.
    pub fn index(
        doc_id: impl Into<String>,
        seq_no: u64,
        primary_term: u64,
        source: impl Into<Vec<u8>>,
    ) -> Self {
        Self::new(SearchOp::Index, doc_id, seq_no, primary_term).with_source(source)
    }

    /// A delete transaction.
    pub fn delete(doc_id: impl Into<String>, seq_no: u64, primary_term: u64) -> Self {
        Self::new(SearchOp::Delete, doc_id, seq_no, primary_term)
    }

    pub fn with_source(mut self, source: impl Into<Vec<u8>>) -> Self {
        self.source = Some(source.into());
        self
    }

    pub fn with_routing(mut self, routing: impl Into<String>) -> Self {
        self.routing = Some(routing.into());
        self
    }

    pub fn with_if_seq_no(mut self, if_seq_no: u64, if_primary_term: u64) -> Self {
        self.if_seq_no = Some(if_seq_no);
        self.if_primary_term = Some(if_primary_term);
        self
    }

    pub fn with_version(mut self, version: u64) -> Self {
        self.version_field = version;
        self
    }

    pub fn with_mapping_gen(mut self, mapping_gen: u64) -> Self {
        self.mapping_gen = mapping_gen;
        self
    }

    pub fn with_pipeline(mut self, pipeline: impl Into<String>) -> Self {
        self.pipeline = Some(pipeline.into());
        self
    }

    /// The flag word the payload carries; derived from the optional fields.
    pub fn derived_flags(&self) -> u16 {
        let mut flags = 0u16;
        if self.source.is_some() {
            flags |= FLAG_HAS_SOURCE;
        }
        if self.routing.is_some() {
            flags |= FLAG_HAS_ROUTING;
        }
        if self.if_seq_no.is_some() || self.if_primary_term.is_some() {
            flags |= FLAG_HAS_IF_SEQ;
        }
        if self.pipeline.is_some() {
            flags |= FLAG_HAS_PIPELINE;
        }
        flags
    }

    /// Encode the payload. `flags` is written as derived, never as supplied.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(64 + self.doc_id.len() + self.source.as_ref().map_or(0, Vec::len));
        out.extend_from_slice(&TXN_MAGIC);
        out.extend_from_slice(&PAYLOAD_VERSION.to_le_bytes());
        out.push(self.op.as_u8());
        out.extend_from_slice(&self.derived_flags().to_le_bytes());
        out.extend_from_slice(&self.seq_no.to_le_bytes());
        out.extend_from_slice(&self.primary_term.to_le_bytes());
        out.extend_from_slice(&self.version_field.to_le_bytes());
        out.extend_from_slice(&self.mapping_gen.to_le_bytes());
        push_str(&mut out, &self.doc_id);
        if let Some(routing) = &self.routing {
            push_str(&mut out, routing);
        }
        if let Some(if_seq_no) = self.if_seq_no {
            out.extend_from_slice(&if_seq_no.to_le_bytes());
            out.extend_from_slice(&self.if_primary_term.unwrap_or(0).to_le_bytes());
        }
        if let Some(pipeline) = &self.pipeline {
            push_str(&mut out, pipeline);
        }
        let source = self.source.as_deref().unwrap_or_default();
        out.extend_from_slice(&(source.len() as u32).to_le_bytes());
        out.extend_from_slice(source);
        out
    }

    /// Decode a payload, refusing a foreign magic, version or op by name.
    pub fn decode(payload: &[u8]) -> Result<Self, StoreError> {
        let mut cursor = PayloadCursor::new(payload, "OSX1");
        let magic = cursor.fixed::<4>()?;
        if magic != TXN_MAGIC {
            return Err(StoreError::RecordRefused {
                magic: String::from_utf8_lossy(&magic).into_owned(),
                version: 0,
                op: 0,
            });
        }
        let version = cursor.u16()?;
        if version != PAYLOAD_VERSION {
            return Err(StoreError::RecordRefused {
                magic: "OSX1".into(),
                version,
                op: 0,
            });
        }
        let op_byte = cursor.u8()?;
        let op = SearchOp::from_u8(op_byte)?;
        let flags = cursor.u16()?;
        let seq_no = cursor.u64()?;
        let primary_term = cursor.u64()?;
        let version_field = cursor.u64()?;
        let mapping_gen = cursor.u64()?;
        let doc_id = cursor.string()?;
        let routing = if flags & FLAG_HAS_ROUTING != 0 {
            Some(cursor.string()?)
        } else {
            None
        };
        let (if_seq_no, if_primary_term) = if flags & FLAG_HAS_IF_SEQ != 0 {
            (Some(cursor.u64()?), Some(cursor.u64()?))
        } else {
            (None, None)
        };
        let pipeline = if flags & FLAG_HAS_PIPELINE != 0 {
            Some(cursor.string()?)
        } else {
            None
        };
        let source_len = cursor.u32()? as usize;
        let source = if source_len == 0 {
            None
        } else {
            Some(cursor.bytes(source_len)?.to_vec())
        };
        if source.is_some() && !op.has_source() {
            return Err(StoreError::RecordRefused {
                magic: "OSX1".into(),
                version,
                op: op_byte,
            });
        }
        Ok(Self {
            op,
            seq_no,
            primary_term,
            version_field,
            mapping_gen,
            doc_id,
            routing,
            if_seq_no,
            if_primary_term,
            pipeline,
            source,
        })
    }

    /// Build the `WalRecord` this transaction is appended as.
    pub fn to_record(&self, index_uuid: Uuid, stamp: u64) -> WalRecord {
        WalRecord {
            lsn: 0,
            container_id: index_uuid,
            stamp,
            ty: self.op.record_type(),
            payload: self.encode(),
        }
    }

    /// Decode from a WAL record, checking the record type agrees with the op.
    pub fn from_record(record: &WalRecord) -> Result<Self, StoreError> {
        let txn = Self::decode(&record.payload)?;
        if txn.op.record_type() != record.ty {
            return Err(StoreError::RecordRefused {
                magic: "OSX1".into(),
                version: PAYLOAD_VERSION,
                op: txn.op.as_u8(),
            });
        }
        Ok(txn)
    }
}

fn push_str(out: &mut Vec<u8>, value: &str) {
    out.extend_from_slice(&(value.len() as u16).to_le_bytes());
    out.extend_from_slice(value.as_bytes());
}

/// The marker kinds (`persistence-v1` §3.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum SearchMarker {
    /// A refresh published a new generation.
    Refresh = 1,
    /// A flush durably checkpointed the translog.
    Flush = 2,
    /// A merge replaced its inputs.
    Merge = 3,
    /// A rollover retired the index.
    Rollover = 4,
    /// Primary promotion raised `primary_term`.
    PrimaryPromotion = 5,
}

impl SearchMarker {
    /// The wire byte.
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    /// Parse the on-disk byte, naming an unknown marker.
    pub fn from_u8(marker: u8) -> Result<Self, StoreError> {
        match marker {
            1 => Ok(Self::Refresh),
            2 => Ok(Self::Flush),
            3 => Ok(Self::Merge),
            4 => Ok(Self::Rollover),
            5 => Ok(Self::PrimaryPromotion),
            other => Err(StoreError::RecordRefused {
                magic: "OSM1".into(),
                version: PAYLOAD_VERSION,
                op: other,
            }),
        }
    }

    /// The wire name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Refresh => "refresh",
            Self::Flush => "flush",
            Self::Merge => "merge",
            Self::Rollover => "rollover",
            Self::PrimaryPromotion => "primary_promotion",
        }
    }
}

impl fmt::Display for SearchMarker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A checkpoint marker as it lives in the translog (`persistence-v1` §3.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchMarkerRecord {
    /// The marker kind.
    pub marker: SearchMarker,
    /// The generation the marker describes.
    pub generation: u64,
    /// The highest sequence number the marker covers.
    pub seq_no_high: u64,
    /// The segment UUIDs the marker commits (merge inputs or outputs).
    pub segment_uuids: Vec<Uuid>,
}

impl SearchMarkerRecord {
    /// A marker with no segments (refresh/flush/rollover).
    pub fn new(marker: SearchMarker, generation: u64, seq_no_high: u64) -> Self {
        Self {
            marker,
            generation,
            seq_no_high,
            segment_uuids: Vec::new(),
        }
    }

    /// Attach the segment UUIDs the marker names.
    pub fn with_segments(mut self, segments: impl IntoIterator<Item = Uuid>) -> Self {
        self.segment_uuids = segments.into_iter().collect();
        self
    }

    /// Encode the payload.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(26 + self.segment_uuids.len() * 16);
        out.extend_from_slice(&MARKER_MAGIC);
        out.extend_from_slice(&PAYLOAD_VERSION.to_le_bytes());
        out.push(self.marker.as_u8());
        out.extend_from_slice(&self.generation.to_le_bytes());
        out.extend_from_slice(&self.seq_no_high.to_le_bytes());
        out.extend_from_slice(&(self.segment_uuids.len() as u32).to_le_bytes());
        for uuid in &self.segment_uuids {
            out.extend_from_slice(uuid.as_bytes());
        }
        out
    }

    /// Decode a marker payload, refusing a foreign magic/version/marker.
    pub fn decode(payload: &[u8]) -> Result<Self, StoreError> {
        let mut cursor = PayloadCursor::new(payload, "OSM1");
        let magic = cursor.fixed::<4>()?;
        if magic != MARKER_MAGIC {
            return Err(StoreError::RecordRefused {
                magic: String::from_utf8_lossy(&magic).into_owned(),
                version: 0,
                op: 0,
            });
        }
        let version = cursor.u16()?;
        if version != PAYLOAD_VERSION {
            return Err(StoreError::RecordRefused {
                magic: "OSM1".into(),
                version,
                op: 0,
            });
        }
        let marker_byte = cursor.u8()?;
        let marker = SearchMarker::from_u8(marker_byte)?;
        let generation = cursor.u64()?;
        let seq_no_high = cursor.u64()?;
        let count = cursor.u32()? as usize;
        let mut segment_uuids = Vec::with_capacity(count.min(1024));
        for _ in 0..count {
            let bytes = cursor.fixed::<16>()?;
            segment_uuids.push(Uuid::from_bytes(bytes));
        }
        Ok(Self {
            marker,
            generation,
            seq_no_high,
            segment_uuids,
        })
    }

    /// Build the marker's `WalRecord`.
    pub fn to_record(&self, index_uuid: Uuid, stamp: u64) -> WalRecord {
        WalRecord {
            lsn: 0,
            container_id: index_uuid,
            stamp,
            ty: WalRecordType::TxnMarker,
            payload: self.encode(),
        }
    }

    /// Decode from a `TxnMarker` record.
    pub fn from_record(record: &WalRecord) -> Result<Self, StoreError> {
        if record.ty != WalRecordType::TxnMarker {
            return Err(StoreError::RecordRefused {
                magic: "OSM1".into(),
                version: PAYLOAD_VERSION,
                op: record.ty as u8,
            });
        }
        Self::decode(&record.payload)
    }
}

/// Append one transaction durably through `DriveWal::append_durable`.
pub async fn append_txn(
    wal: &DriveWal,
    index_uuid: Uuid,
    txn: &SearchTxn,
    stamp: u64,
) -> Result<DurableAck, StoreError> {
    let ack = wal
        .append_durable(
            index_uuid,
            stamp,
            txn.op.record_type(),
            txn.encode(),
            None,
        )
        .await?;
    Ok(ack)
}

/// Enqueue one transaction into the WAL's group-commit queue **without**
/// flushing (`DriveWal::append_pending`).
///
/// A `_bulk` stages every writable item this way, flushes once per shard
/// (`ShardStore::flush_pending`), and only then acknowledges the items whose
/// records the flush carried — so one request pays one durability syscall the
/// way OpenSearch's `index.translog.durability: request` does.
pub async fn append_txn_pending(
    wal: &DriveWal,
    index_uuid: Uuid,
    txn: &SearchTxn,
    stamp: u64,
) -> Result<PendingRecord, StoreError> {
    let record = wal
        .append_pending(
            index_uuid,
            stamp,
            txn.op.record_type(),
            txn.encode(),
            None,
        )
        .await?;
    Ok(record)
}

/// Append one transaction on a blocking thread through
/// `DriveWal::append_durable_blocking`. The call is wrapped in the seam so it
/// cannot be mistaken for worker-thread work.
pub fn append_txn_blocking(
    wal: &DriveWal,
    index_uuid: Uuid,
    txn: &SearchTxn,
    stamp: u64,
) -> Result<DurableAck, StoreError> {
    blocking::run_site("wal_append", || {
        wal.append_durable_blocking(
            index_uuid,
            stamp,
            txn.op.record_type(),
            txn.encode(),
            None,
        )
        .map_err(StoreError::from)
    })
}

/// Append one marker durably through `DriveWal::append_durable`.
pub async fn append_marker(
    wal: &DriveWal,
    index_uuid: Uuid,
    marker: &SearchMarkerRecord,
    stamp: u64,
) -> Result<DurableAck, StoreError> {
    let ack = wal
        .append_durable(
            index_uuid,
            stamp,
            WalRecordType::TxnMarker,
            marker.encode(),
            None,
        )
        .await?;
    Ok(ack)
}

/// Append one marker on a blocking thread through
/// `DriveWal::append_durable_blocking`.
pub fn append_marker_blocking(
    wal: &DriveWal,
    index_uuid: Uuid,
    marker: &SearchMarkerRecord,
    stamp: u64,
) -> Result<DurableAck, StoreError> {
    blocking::run_site("wal_marker", || {
        wal.append_durable_blocking(
            index_uuid,
            stamp,
            WalRecordType::TxnMarker,
            marker.encode(),
            None,
        )
        .map_err(StoreError::from)
    })
}

/// The `SyncMode` a search txn inherits from its WAL.
pub fn sync_mode(wal: &DriveWal) -> SyncMode {
    wal.sync
}

/// Whether an acknowledgement may count toward the `013` durable contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AckDurability {
    /// The record was fsynced; this ack may satisfy a durable quorum.
    Durable,
    /// The record is only in the write cache; it must never satisfy a durable
    /// quorum.
    Memory,
}

impl AckDurability {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Durable => "durable",
            Self::Memory => "memory",
        }
    }

    /// Whether this acknowledgement counts toward a durable quorum.
    pub fn counts(self) -> bool {
        self == Self::Durable
    }
}

/// Classify one WAL acknowledgement by the `013` contract.
pub fn classify_ack(ack: &DurableAck) -> AckDurability {
    match ack.kind {
        AckKind::Durable => AckDurability::Durable,
        AckKind::Memory => AckDurability::Memory,
    }
}

/// The outcome of one group-commit batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupCommitOutcome {
    /// Records submitted to the batch.
    pub requested: usize,
    /// Acknowledgements that count toward a durable quorum.
    pub durable: usize,
    /// Acknowledgements that are memory-only.
    pub memory: usize,
    /// The durable quorum the caller required.
    pub required: usize,
    /// Whether `durable >= required` under a durable `SyncMode`.
    pub satisfied: bool,
    /// The `SyncMode` of the WAL that acknowledged.
    pub sync: SyncMode,
    /// Lowest and highest LSN in the batch (`0` for an empty batch).
    pub first_lsn: u64,
    pub last_lsn: u64,
}

impl GroupCommitOutcome {
    /// Summarise acknowledgements against a required durable quorum.
    pub fn from_acks(sync: SyncMode, acks: &[DurableAck], required: usize) -> Self {
        let durable = acks
            .iter()
            .filter(|ack| classify_ack(ack).counts())
            .count();
        let memory = acks.len().saturating_sub(durable);
        let (first_lsn, last_lsn) = if acks.is_empty() {
            (0, 0)
        } else {
            (
                acks.iter().map(|ack| ack.lsn).min().unwrap_or(0),
                acks.iter().map(|ack| ack.lsn).max().unwrap_or(0),
            )
        };
        Self {
            requested: acks.len(),
            durable,
            memory,
            required,
            satisfied: !matches!(sync, SyncMode::None) && durable >= required,
            sync,
            first_lsn,
            last_lsn,
        }
    }
}

/// Count only crash-durable acknowledgements toward the `013` quorum.
///
/// A `SyncMode::None` WAL never has a durable acknowledgement, so it is refused
/// as [`StoreError::Volatile`] instead of being counted as if it had fsynced.
/// An insufficient number of durable acks is a named translog refusal.
pub fn quorum_after_013(
    shard: u32,
    sync: SyncMode,
    acknowledgements: &[DurableAck],
    required: usize,
) -> Result<usize, StoreError> {
    if matches!(sync, SyncMode::None) {
        return Err(StoreError::Volatile { shard });
    }
    let durable = acknowledgements
        .iter()
        .filter(|ack| classify_ack(ack).counts())
        .count();
    if durable < required {
        return Err(StoreError::Wal {
            detail: format!(
                "durable write quorum not reached: {durable} of {required} acknowledgements are durable ({} are memory-only)",
                acknowledgements.len().saturating_sub(durable)
            ),
        });
    }
    Ok(durable)
}

/// Append transactions as one group: every append is spawned concurrently so
/// the WAL's group-commit window batches their fsyncs, then the real
/// acknowledgements are counted against the `013` durable contract.
pub async fn append_txn_group(
    wal: &std::sync::Arc<DriveWal>,
    index_uuid: Uuid,
    txns: &[SearchTxn],
    stamp: u64,
    required: usize,
) -> Result<GroupCommitOutcome, StoreError> {
    let mut tasks = Vec::with_capacity(txns.len());
    for txn in txns {
        let wal = std::sync::Arc::clone(wal);
        let txn = txn.clone();
        tasks.push(tokio::spawn(async move {
            append_txn(&wal, index_uuid, &txn, stamp).await
        }));
    }
    let mut acks = Vec::with_capacity(tasks.len());
    for task in tasks {
        let ack = task.await.map_err(|error| StoreError::Wal {
            detail: format!("group append task failed: {error}"),
        })??;
        acks.push(ack);
    }
    Ok(GroupCommitOutcome::from_acks(wal.sync, &acks, required))
}

/// Bounds-checked little-endian reader for the two payload formats.
struct PayloadCursor<'a> {
    bytes: &'a [u8],
    at: usize,
    what: &'static str,
}

impl<'a> PayloadCursor<'a> {
    fn new(bytes: &'a [u8], what: &'static str) -> Self {
        Self {
            bytes,
            at: 0,
            what,
        }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], StoreError> {
        let end = self.at.checked_add(len).ok_or_else(|| self.truncated(len))?;
        if end > self.bytes.len() {
            return Err(self.truncated(len));
        }
        let slice = &self.bytes[self.at..end];
        self.at = end;
        Ok(slice)
    }

    fn truncated(&self, need: usize) -> StoreError {
        StoreError::Wal {
            detail: format!(
                "{} payload is truncated: need {need} bytes at offset {}, have {}",
                self.what,
                self.at,
                self.bytes.len()
            ),
        }
    }

    fn fixed<const N: usize>(&mut self) -> Result<[u8; N], StoreError> {
        let slice = self.take(N)?;
        let mut out = [0u8; N];
        out.copy_from_slice(slice);
        Ok(out)
    }

    fn u8(&mut self) -> Result<u8, StoreError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, StoreError> {
        Ok(u16::from_le_bytes(self.fixed::<2>()?))
    }

    fn u32(&mut self) -> Result<u32, StoreError> {
        Ok(u32::from_le_bytes(self.fixed::<4>()?))
    }

    fn u64(&mut self) -> Result<u64, StoreError> {
        Ok(u64::from_le_bytes(self.fixed::<8>()?))
    }

    fn string(&mut self) -> Result<String, StoreError> {
        let len = self.u16()? as usize;
        let bytes = self.take(len)?;
        String::from_utf8(bytes.to_vec()).map_err(|error| StoreError::Wal {
            detail: format!("{} string is not UTF-8: {error}", self.what),
        })
    }

    fn bytes(&mut self, len: usize) -> Result<&'a [u8], StoreError> {
        self.take(len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn txn() -> SearchTxn {
        SearchTxn::index("doc-1", 7, 3, br#"{"title":"hello"}"#.to_vec())
            .with_routing("r1")
            .with_if_seq_no(5, 2)
            .with_version(4)
            .with_mapping_gen(9)
    }

    #[test]
    fn a_transaction_round_trips_with_every_optional_field() {
        let original = txn();
        let decoded = SearchTxn::decode(&original.encode()).unwrap();
        assert_eq!(decoded, original);
        assert_eq!(decoded.source.as_deref(), Some(br#"{"title":"hello"}"#.as_slice()));
        assert_eq!(decoded.routing.as_deref(), Some("r1"));
    }

    #[test]
    fn a_delete_carries_no_source() {
        let delete = SearchTxn::delete("doc-2", 8, 3);
        let decoded = SearchTxn::decode(&delete.encode()).unwrap();
        assert_eq!(decoded.op, SearchOp::Delete);
        assert!(decoded.source.is_none());
        assert_eq!(delete.op.record_type(), WalRecordType::Delete);
        assert_eq!(txn().op.record_type(), WalRecordType::Put);
    }

    #[test]
    fn a_foreign_op_or_version_is_refused_by_name() {
        let mut bytes = txn().encode();
        bytes[6] = 9; // op byte
        let error = SearchTxn::decode(&bytes).unwrap_err();
        assert!(matches!(error, StoreError::RecordRefused { op: 9, .. }));
        assert!(error.to_string().contains("op=9"));

        let mut bytes = txn().encode();
        bytes[4..6].copy_from_slice(&9u16.to_le_bytes());
        let error = SearchTxn::decode(&bytes).unwrap_err();
        assert!(matches!(
            error,
            StoreError::RecordRefused {
                version: 9,
                op: 0,
                ..
            }
        ));

        let error = SearchTxn::decode(b"XXXX\x01\x00").unwrap_err();
        assert!(matches!(error, StoreError::RecordRefused { .. }));
        assert!(error.to_string().contains("XXXX"));
    }

    #[test]
    fn a_truncated_payload_is_refused() {
        let bytes = txn().encode();
        for cut in [5, 10, 30, bytes.len() - 1] {
            let error = SearchTxn::decode(&bytes[..cut]).unwrap_err();
            assert!(matches!(error, StoreError::Wal { .. }), "{error}");
        }
    }

    #[test]
    fn the_record_type_must_agree_with_the_op() {
        let record = WalRecord {
            lsn: 1,
            container_id: Uuid::now_v7(),
            stamp: 0,
            ty: WalRecordType::Delete,
            payload: txn().encode(),
        };
        let error = SearchTxn::from_record(&record).unwrap_err();
        assert!(matches!(error, StoreError::RecordRefused { .. }));
    }

    #[test]
    fn a_marker_round_trips_with_its_segment_uuids() {
        let segments = vec![Uuid::now_v7(), Uuid::now_v7()];
        let marker = SearchMarkerRecord::new(SearchMarker::Merge, 11, 900).with_segments(segments);
        let decoded = SearchMarkerRecord::decode(&marker.encode()).unwrap();
        assert_eq!(decoded, marker);
        assert_eq!(decoded.segment_uuids.len(), 2);
    }

    #[test]
    fn an_unknown_marker_is_refused_by_name() {
        let mut bytes = SearchMarkerRecord::new(SearchMarker::Flush, 1, 1).encode();
        bytes[6] = 42;
        let error = SearchMarkerRecord::decode(&bytes).unwrap_err();
        assert!(matches!(error, StoreError::RecordRefused { op: 42, .. }));
    }

    #[test]
    fn only_durable_acks_count_toward_the_013_quorum() {
        let durable = DurableAck {
            replica: "node-1".into(),
            drive_id: "drive".into(),
            lsn: 4,
            kind: AckKind::Durable,
        };
        let memory = DurableAck {
            replica: "node-1".into(),
            drive_id: "drive".into(),
            lsn: 5,
            kind: AckKind::Memory,
        };
        assert_eq!(classify_ack(&durable), AckDurability::Durable);
        assert_eq!(classify_ack(&memory), AckDurability::Memory);

        let acks = [durable.clone(), memory.clone()];
        let outcome = GroupCommitOutcome::from_acks(SyncMode::Fdatasync, &acks, 2);
        assert_eq!(outcome.durable, 1);
        assert_eq!(outcome.memory, 1);
        assert!(!outcome.satisfied, "a memory ack never satisfies the quorum");
        assert_eq!((outcome.first_lsn, outcome.last_lsn), (4, 5));

        assert_eq!(
            quorum_after_013(0, SyncMode::Fdatasync, &acks, 1).unwrap(),
            1
        );
        let short = quorum_after_013(0, SyncMode::Fdatasync, &acks, 2).unwrap_err();
        assert!(matches!(short, StoreError::Wal { .. }));
        assert!(short.to_string().contains("durable write quorum not reached"));
        let volatile = quorum_after_013(3, SyncMode::None, &[durable], 1).unwrap_err();
        assert!(matches!(volatile, StoreError::Volatile { shard: 3 }));
        assert_eq!(volatile.code(), "cluster_block_exception");
    }

    #[tokio::test]
    async fn a_group_append_batches_fsyncs_and_reports_real_acks() {
        let dir = tempfile::tempdir().unwrap();
        let metrics = std::sync::Arc::new(spacestorage_storage::WalMetrics::default());
        let wal = std::sync::Arc::new(
            DriveWal::open(
                "search-group".into(),
                dir.path().to_path_buf(),
                SyncMode::Fdatasync,
                std::time::Duration::from_millis(2),
                1024 * 1024,
                "node-1",
                std::sync::Arc::clone(&metrics),
            )
            .await
            .unwrap(),
        );
        let index = Uuid::now_v7();
        let txns: Vec<SearchTxn> = (0..16)
            .map(|doc| SearchTxn::index(format!("d{doc}"), doc, 1, br#"{"n":1}"#.to_vec()))
            .collect();
        let outcome = append_txn_group(&wal, index, &txns, 1, txns.len())
            .await
            .unwrap();
        assert_eq!(outcome.requested, 16);
        assert_eq!(outcome.durable, 16);
        assert_eq!(outcome.memory, 0);
        assert!(outcome.satisfied);
        assert_eq!(outcome.last_lsn - outcome.first_lsn, 15);
        assert_eq!(wal.durable_lsn(), outcome.last_lsn);
        let fsyncs = metrics
            .wal_fsync_total
            .load(std::sync::atomic::Ordering::Relaxed);
        assert!(fsyncs >= 1, "at least one fsync happened");
        assert!(
            fsyncs < 16,
            "the group-commit window batched 16 appends into {fsyncs} fsyncs"
        );
    }

    #[tokio::test]
    async fn a_memory_only_wal_is_reported_honestly_and_never_satisfies_quorum() {
        let dir = tempfile::tempdir().unwrap();
        let wal = std::sync::Arc::new(
            DriveWal::open(
                "search-memory".into(),
                dir.path().to_path_buf(),
                SyncMode::None,
                std::time::Duration::from_millis(2),
                1024 * 1024,
                "node-1",
                std::sync::Arc::new(spacestorage_storage::WalMetrics::default()),
            )
            .await
            .unwrap(),
        );
        let index = Uuid::now_v7();
        let txns = [SearchTxn::index("d1", 1, 1, b"{}".to_vec())];
        let outcome = append_txn_group(&wal, index, &txns, 1, 1).await.unwrap();
        assert_eq!(outcome.memory, 1);
        assert_eq!(outcome.durable, 0);
        assert!(!outcome.satisfied);
        assert_eq!(outcome.sync, SyncMode::None);
        let error = quorum_after_013(0, outcome.sync, &[], 1).unwrap_err();
        assert!(matches!(error, StoreError::Volatile { .. }));
    }

    #[test]
    fn markers_and_transactions_do_not_decode_as_each_other() {
        let marker = SearchMarkerRecord::new(SearchMarker::Flush, 1, 1);
        assert!(matches!(
            SearchTxn::decode(&marker.encode()),
            Err(StoreError::RecordRefused { .. })
        ));
        let txn_bytes = txn().encode();
        assert!(matches!(
            SearchMarkerRecord::decode(&txn_bytes),
            Err(StoreError::RecordRefused { .. })
        ));
    }
}
