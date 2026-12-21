//! Cassandra table storage: memtable, immutable SSTables, bloom filters,
//! compaction and the durable commit log.
//!
//! The write path is the same one the rest of the product uses:
//!
//! 1. apply the mutation to the in-memory memtable (last-write-wins per cell),
//! 2. when no neutral commit service is wired, append the mutation to the
//!    node's private [`spacestorage_storage::DriveWal`] and wait for durability;
//!    user rows use the product commit path instead (030 phase 6),
//! 3. flush the memtable to an SSTable when it grows past the threshold.
//!
//! Reads merge the memtable with every overlapping SSTable by cell timestamp,
//! then apply tombstones, TTL expiry and range tombstones. Compaction rewrites
//! the SSTables, dropping shadowed cells and expired tombstones after
//! `gc_grace_seconds`.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use spacestorage_commit::{
    CommitError, CommitRequest, CommitService, Committed, KeyLeaseTerm,
    Mutation as CommitMutation, QuorumLevel,
};
use spacestorage_storage::{DriveWal, StorageError, SyncMode, WalMetrics, WalRecordType};
use spacestorage_types::ExpectedVersion;

use crate::error::CassandraError;

/// How a user-row mutation is made durable before the memtable apply.
#[derive(Clone)]
pub enum RowDurability {
    /// Acknowledgement follows the neutral commit service (030).
    Commit {
        namespace: String,
        container: String,
        level: Option<QuorumLevel>,
        expected: Option<ExpectedVersion>,
        idempotency: Option<spacestorage_types::IdempotencyToken>,
        leadership: Option<KeyLeaseTerm>,
        commit: Arc<dyn CommitService>,
    },
    /// Legacy private commit log (schema / unit tests without a service).
    PrivateWal,
}

fn synthetic_private_commit() -> Committed {
    Committed {
        container_id: Uuid::nil(),
        key: Vec::new(),
        version: spacestorage_commit::CommittedVersion {
            op_id: Uuid::nil(),
            hlc: spacestorage_commit::HlcStamp {
                domain_id: String::new(),
                physical_micros: 0,
                logical: 0,
                node_id: Uuid::nil(),
            },
            tombstone: false,
            token: None,
        },
        durable_acks: 0,
        required: 0,
        non_durable_acks: 0,
        applied_level: QuorumLevel::One,
        crash_durable: false,
        interim: spacestorage_commit::Interim::None,
        idempotent_replay: false,
        attempts: 1,
    }
}

pub(crate) fn map_commit_error(error: CommitError) -> CassandraError {
    match error {
        CommitError::QuorumMiss {
            level,
            required,
            durable_acks,
            ..
        } => CassandraError::Unavailable {
            consistency: format!("{level:?}"),
            required,
            alive: durable_acks,
        },
        CommitError::QuorumUnsatisfiable { required, .. } => CassandraError::Unavailable {
            consistency: "quorum".into(),
            required,
            alive: 0,
        },
        CommitError::PlacementUnsatisfiable => {
            CassandraError::Storage("placement_unsatisfiable".into())
        }
        CommitError::ExpectedVersionMismatch { .. } | CommitError::NotLeader { .. } => {
            CassandraError::ConditionalFailed("expected_version_mismatch".into())
        }
        CommitError::IdempotencyConflict => {
            CassandraError::Storage("idempotency_conflict".into())
        }
        CommitError::ContainerNotCommitted | CommitError::ContainerNotFound => {
            CassandraError::Storage("container_not_committed".into())
        }
        other => CassandraError::Storage(other.to_string()),
    }
}

/// SSTable magic: `SSCQL1` + format byte.
const MAGIC: &[u8; 8] = b"SSCQL1\0\0";
const FORMAT_VERSION: u16 = 1;
pub const DEFAULT_MEMTABLE_FLUSH_BYTES: usize = 4 * 1024 * 1024;

/// Storage-level tuning.
#[derive(Debug, Clone)]
pub struct StoreConfig {
    pub memtable_flush_bytes: usize,
    pub bloom_fp_chance: f64,
    pub sync: SyncMode,
    pub max_sstables_before_compaction: usize,
}

impl Default for StoreConfig {
    fn default() -> Self {
        Self {
            memtable_flush_bytes: DEFAULT_MEMTABLE_FLUSH_BYTES,
            bloom_fp_chance: 0.01,
            sync: SyncMode::Fdatasync,
            max_sstables_before_compaction: 4,
        }
    }
}

// ---------------------------------------------------------------------------
// Mutation model
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Default, serde::Serialize, serde::Deserialize)]
pub struct CellKey {
    /// Encoded clustering prefix (`keys::encode_clustering`); empty for tables
    /// without clustering columns.
    pub clustering: Vec<u8>,
    /// Column name; empty for a row tombstone.
    pub column: String,
    /// Collection element path (`keys::encode_path`); empty for scalar cells.
    pub path: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Cell {
    /// `None` is a tombstone.
    pub value: Option<Vec<u8>>,
    /// Write timestamp in microseconds (Cassandra convention).
    pub ts: i64,
    /// Expiry as Unix milliseconds, for TTL cells.
    pub expires_at: Option<i64>,
    /// Deletion time (Unix milliseconds), tombstones only.
    pub deleted_at: Option<i64>,
}

impl Cell {
    pub fn value(value: Vec<u8>, ts: i64, expires_at: Option<i64>) -> Self {
        Self {
            value: Some(value),
            ts,
            expires_at,
            deleted_at: None,
        }
    }

    pub fn tombstone(ts: i64, deleted_at: i64) -> Self {
        Self {
            value: None,
            ts,
            expires_at: None,
            deleted_at: Some(deleted_at),
        }
    }

    pub fn is_tombstone(&self) -> bool {
        self.value.is_none()
    }

    /// Whether this cell is a logically deleted marker.
    pub fn is_deletion(&self) -> bool {
        self.value.is_none()
    }

    pub fn is_expired(&self, now_ms: i64) -> bool {
        self.expires_at.is_some_and(|at| at <= now_ms)
    }

    /// Newer wins; on equal timestamps a tombstone wins (Cassandra deletes on
    /// tie). A newer live cell beats an older tombstone only if its timestamp is
    /// strictly greater.
    pub fn supersedes(&self, other: &Cell) -> bool {
        if self.ts != other.ts {
            return self.ts > other.ts;
        }
        self.is_tombstone() && !other.is_tombstone()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RangeTombstone {
    pub start: Vec<u8>,
    pub end: Vec<u8>,
    pub ts: i64,
    pub deleted_at: i64,
}

#[derive(Debug, Clone, Default)]
pub struct Partition {
    pub cells: BTreeMap<CellKey, Cell>,
    pub static_cells: BTreeMap<(String, Vec<u8>), Cell>,
    pub partition_tombstone: Option<Cell>,
    pub range_tombstones: Vec<RangeTombstone>,
}

impl Partition {
    pub fn merge_cell(&mut self, key: CellKey, cell: Cell) {
        match self.cells.get(&key) {
            Some(existing) if !cell.supersedes(existing) => {}
            _ => {
                self.cells.insert(key, cell);
            }
        }
    }

    pub fn merge_static(&mut self, key: (String, Vec<u8>), cell: Cell) {
        match self.static_cells.get(&key) {
            Some(existing) if !cell.supersedes(existing) => {}
            _ => {
                self.static_cells.insert(key, cell);
            }
        }
    }

    pub fn merge(&mut self, other: &Partition) {
        for (k, v) in &other.cells {
            self.merge_cell(k.clone(), v.clone());
        }
        for (k, v) in &other.static_cells {
            self.merge_static(k.clone(), v.clone());
        }
        if let Some(t) = &other.partition_tombstone {
            match &self.partition_tombstone {
                Some(existing) if !t.supersedes(existing) => {}
                _ => self.partition_tombstone = Some(t.clone()),
            }
        }
        for rt in &other.range_tombstones {
            if !self.range_tombstones.contains(rt) {
                self.range_tombstones.push(rt.clone());
            }
        }
        self.range_tombstones.sort_by(|a, b| a.start.cmp(&b.start));
    }

    /// Drop cells hidden by TTL expiry, row/partition tombstones or range
    /// tombstones. `now_ms` is the read timestamp.
    pub fn visible(&self, now_ms: i64, include_tombstones: bool) -> Partition {
        let mut out = Partition::default();
        if let Some(t) = &self.partition_tombstone {
            if !include_tombstones && t.ts >= 0 {
                // A live partition tombstone hides the whole partition.
                return out;
            }
            out.partition_tombstone = Some(t.clone());
        }
        for (key, cell) in &self.cells {
            if cell.is_expired(now_ms) {
                continue;
            }
            if let Some(t) = &self.partition_tombstone {
                if t.ts >= cell.ts {
                    continue;
                }
            }
            let hidden = self.range_tombstones.iter().any(|rt| {
                rt.ts >= cell.ts && key.clustering >= rt.start && key.clustering < rt.end
            });
            if hidden && !include_tombstones {
                continue;
            }
            if cell.is_tombstone() && !include_tombstones && key.column.is_empty() {
                // Row tombstone: the executor needs it to hide older rows from
                // other sources, so keep it in the merged view.
            }
            out.cells.insert(key.clone(), cell.clone());
        }
        for (key, cell) in &self.static_cells {
            if cell.is_expired(now_ms) {
                continue;
            }
            out.static_cells.insert(key.clone(), cell.clone());
        }
        out.range_tombstones = self.range_tombstones.clone();
        out
    }

    /// Number of live cells (diagnostics).
    pub fn live_cells(&self, now_ms: i64) -> usize {
        self.cells
            .values()
            .filter(|c| !c.is_tombstone() && !c.is_expired(now_ms))
            .count()
    }
}

/// One column mutation.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CellOp {
    pub key: CellKey,
    pub cell: Cell,
    pub is_static: bool,
}

/// A single row mutation, durable as one commit-log record.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Mutation {
    pub keyspace: String,
    pub table: String,
    pub partition: Vec<u8>,
    pub partition_tombstone: Option<Cell>,
    pub range_tombstones: Vec<RangeTombstone>,
    pub ops: Vec<CellOp>,
    /// Timestamp the coordinator applied (for diagnostics / tracing).
    pub timestamp: i64,
}

impl Mutation {
    pub fn new(keyspace: &str, table: &str, partition: Vec<u8>, timestamp: i64) -> Self {
        Self {
            keyspace: keyspace.into(),
            table: table.into(),
            partition,
            partition_tombstone: None,
            range_tombstones: Vec::new(),
            ops: Vec::new(),
            timestamp,
        }
    }

    pub fn push(&mut self, key: CellKey, cell: Cell, is_static: bool) {
        self.ops.push(CellOp {
            key,
            cell,
            is_static,
        });
    }

    /// Compact binary encoding used by the commit log.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(64 + self.ops.len() * 48);
        out.push(1u8);
        put_str(&mut out, &self.keyspace);
        put_str(&mut out, &self.table);
        put_bytes(&mut out, &self.partition);
        out.extend_from_slice(&self.timestamp.to_be_bytes());
        match &self.partition_tombstone {
            Some(c) => {
                out.push(1);
                encode_cell(&mut out, c);
            }
            None => out.push(0),
        }
        out.extend_from_slice(&(self.range_tombstones.len() as u32).to_be_bytes());
        for rt in &self.range_tombstones {
            put_bytes(&mut out, &rt.start);
            put_bytes(&mut out, &rt.end);
            out.extend_from_slice(&rt.ts.to_be_bytes());
            out.extend_from_slice(&rt.deleted_at.to_be_bytes());
        }
        out.extend_from_slice(&(self.ops.len() as u32).to_be_bytes());
        for op in &self.ops {
            put_bytes(&mut out, &op.key.clustering);
            put_str(&mut out, &op.key.column);
            put_bytes(&mut out, &op.key.path);
            out.push(u8::from(op.is_static));
            encode_cell(&mut out, &op.cell);
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, CassandraError> {
        let mut r = Reader::new(bytes);
        let version = r.u8()?;
        if version != 1 {
            return Err(CassandraError::Storage(format!(
                "unsupported mutation format {version}"
            )));
        }
        let keyspace = r.string()?;
        let table = r.string()?;
        let partition = r.bytes()?.to_vec();
        let timestamp = r.i64()?;
        let partition_tombstone = if r.u8()? == 1 {
            Some(decode_cell(&mut r)?)
        } else {
            None
        };
        let range_count = r.u32()?;
        let mut range_tombstones = Vec::with_capacity(range_count as usize);
        for _ in 0..range_count {
            range_tombstones.push(RangeTombstone {
                start: r.bytes()?.to_vec(),
                end: r.bytes()?.to_vec(),
                ts: r.i64()?,
                deleted_at: r.i64()?,
            });
        }
        let op_count = r.u32()?;
        let mut ops = Vec::with_capacity(op_count as usize);
        for _ in 0..op_count {
            let key = CellKey {
                clustering: r.bytes()?.to_vec(),
                column: r.string()?,
                path: r.bytes()?.to_vec(),
            };
            let is_static = r.u8()? == 1;
            ops.push(CellOp {
                key,
                cell: decode_cell(&mut r)?,
                is_static,
            });
        }
        Ok(Self {
            keyspace,
            table,
            partition,
            partition_tombstone,
            range_tombstones,
            ops,
            timestamp,
        })
    }
}

fn encode_cell(out: &mut Vec<u8>, cell: &Cell) {
    out.extend_from_slice(&cell.ts.to_be_bytes());
    out.extend_from_slice(&cell.expires_at.unwrap_or(0).to_be_bytes());
    out.extend_from_slice(&cell.deleted_at.unwrap_or(0).to_be_bytes());
    match &cell.value {
        Some(v) => put_bytes(out, v),
        None => out.extend_from_slice(&(-1i32).to_be_bytes()),
    }
}

fn decode_cell(r: &mut Reader<'_>) -> Result<Cell, CassandraError> {
    let ts = r.i64()?;
    let expires_at = match r.i64()? {
        0 => None,
        v => Some(v),
    };
    let deleted_at = match r.i64()? {
        0 => None,
        v => Some(v),
    };
    let value = match r.i32()? {
        -1 => None,
        n if n >= 0 => Some(r.take(n as usize)?.to_vec()),
        _ => return Err(CassandraError::Storage("negative cell length".into())),
    };
    Ok(Cell {
        value,
        ts,
        expires_at,
        deleted_at,
    })
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    put_bytes(out, s.as_bytes());
}

fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    out.extend_from_slice(&(b.len() as u32).to_be_bytes());
    out.extend_from_slice(b);
}

pub(crate) struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], CassandraError> {
        if self.pos + n > self.data.len() {
            return Err(CassandraError::Storage("truncated record".into()));
        }
        let s = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    fn u8(&mut self) -> Result<u8, CassandraError> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, CassandraError> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn i32(&mut self) -> Result<i32, CassandraError> {
        Ok(i32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn i64(&mut self) -> Result<i64, CassandraError> {
        Ok(i64::from_be_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn bytes(&mut self) -> Result<&'a [u8], CassandraError> {
        let n = self.u32()? as usize;
        self.take(n)
    }

    fn string(&mut self) -> Result<String, CassandraError> {
        let b = self.bytes()?;
        String::from_utf8(b.to_vec())
            .map_err(|_| CassandraError::Storage("invalid UTF-8 in record".into()))
    }
}

// ---------------------------------------------------------------------------
// Bloom filter
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct BloomFilter {
    bits: Vec<u8>,
    hashes: u32,
}

impl BloomFilter {
    pub fn build(keys: &[Vec<u8>], fp_chance: f64) -> Self {
        let n = keys.len().max(1);
        let fp = fp_chance.clamp(1e-6, 0.5);
        let bits_needed = ((-(n as f64) * fp.ln()) / (2f64.ln().powi(2))).ceil() as usize;
        let bits = bits_needed.max(64);
        let hashes = ((bits as f64 / n as f64) * 2f64.ln()).ceil().max(1.0) as u32;
        let mut filter = Self {
            bits: vec![0u8; bits.div_ceil(8)],
            hashes,
        };
        for key in keys {
            filter.insert(key);
        }
        filter
    }

    fn positions(&self, key: &[u8]) -> (u64, u64) {
        let h1 = crate::keys::murmur3_x64_128(key, 0).0;
        let h2 = crate::keys::murmur3_x64_128(key, 1).0 | 1;
        (h1, h2)
    }

    pub fn insert(&mut self, key: &[u8]) {
        let (h1, h2) = self.positions(key);
        let total = (self.bits.len() * 8) as u64;
        for i in 0..self.hashes as u64 {
            let bit = (h1.wrapping_add(i.wrapping_mul(h2)) % total) as usize;
            self.bits[bit / 8] |= 1 << (bit % 8);
        }
    }

    pub fn might_contain(&self, key: &[u8]) -> bool {
        if self.bits.is_empty() {
            return true;
        }
        let (h1, h2) = self.positions(key);
        let total = (self.bits.len() * 8) as u64;
        (0..self.hashes as u64).all(|i| {
            let bit = (h1.wrapping_add(i.wrapping_mul(h2)) % total) as usize;
            self.bits[bit / 8] & (1 << (bit % 8)) != 0
        })
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.hashes.to_be_bytes());
        out.extend_from_slice(&(self.bits.len() as u32).to_be_bytes());
        out.extend_from_slice(&self.bits);
    }

    pub(crate) fn decode(r: &mut Reader<'_>) -> Result<Self, CassandraError> {
        let hashes = r.u32()?;
        let len = r.u32()? as usize;
        Ok(Self {
            hashes,
            bits: r.take(len)?.to_vec(),
        })
    }
}

// ---------------------------------------------------------------------------
// SSTable
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct SSTable {
    pub path: PathBuf,
    data: Vec<u8>,
    index: BTreeMap<Vec<u8>, u64>,
    bloom: BloomFilter,
    pub created_at_ms: i64,
    pub size_bytes: u64,
}

impl SSTable {
    pub fn open(path: &Path) -> Result<Self, CassandraError> {
        let data = std::fs::read(path)
            .map_err(|e| CassandraError::Storage(format!("read {}: {e}", path.display())))?;
        Self::from_bytes(path.to_path_buf(), data)
    }

    fn from_bytes(path: PathBuf, data: Vec<u8>) -> Result<Self, CassandraError> {
        if data.len() < 8 + 2 + 4 + 4 + 4 {
            return Err(CassandraError::Storage("SSTable is too short".into()));
        }
        if &data[..8] != MAGIC {
            return Err(CassandraError::Storage("bad SSTable magic".into()));
        }
        let mut r = Reader::new(&data);
        r.take(8)?;
        let version = u16::from_be_bytes(r.take(2)?.try_into().unwrap());
        if version != FORMAT_VERSION {
            return Err(CassandraError::Storage(format!(
                "unsupported SSTable format {version}"
            )));
        }
        // Footer: index_offset (8) + bloom_offset (8) + created_at (8) + crc (4).
        let footer_pos = data.len() - 8 - 8 - 8 - 4;
        let expected_crc = u32::from_be_bytes(data[data.len() - 4..].try_into().unwrap());
        let actual_crc = crc32(&data[..data.len() - 4]);
        if expected_crc != actual_crc {
            return Err(CassandraError::Storage(format!(
                "SSTable checksum mismatch for {}",
                path.display()
            )));
        }
        let index_offset =
            u64::from_be_bytes(data[footer_pos..footer_pos + 8].try_into().unwrap()) as usize;
        let bloom_offset =
            u64::from_be_bytes(data[footer_pos + 8..footer_pos + 16].try_into().unwrap()) as usize;
        let created_at_ms =
            i64::from_be_bytes(data[footer_pos + 16..footer_pos + 24].try_into().unwrap());
        let mut r = Reader::new(&data);
        r.pos = index_offset;
        let count = r.u32()? as usize;
        let mut index = BTreeMap::new();
        for _ in 0..count {
            let key = r.bytes()?.to_vec();
            let offset = u64::from_be_bytes(r.take(8)?.try_into().unwrap());
            index.insert(key, offset);
        }
        r.pos = bloom_offset;
        let bloom = BloomFilter::decode(&mut r)?;
        Ok(Self {
            path,
            data,
            index,
            bloom,
            created_at_ms,
            size_bytes: 0,
        })
    }

    pub fn partition_count(&self) -> usize {
        self.index.len()
    }

    pub fn contains_key(&self, key: &[u8]) -> bool {
        self.bloom.might_contain(key)
    }

    pub fn get(&self, key: &[u8]) -> Result<Option<Partition>, CassandraError> {
        if !self.bloom.might_contain(key) {
            return Ok(None);
        }
        let Some(offset) = self.index.get(key) else {
            return Ok(None);
        };
        let mut r = Reader::new(&self.data);
        r.pos = *offset as usize;
        let mut partition = Partition::default();
        decode_partition_body(&mut r, &mut partition)?;
        Ok(Some(partition))
    }

    pub fn iter(&self) -> impl Iterator<Item = (&Vec<u8>, u64)> {
        self.index.iter().map(|(k, v)| (k, *v))
    }

    pub fn partitions(&self) -> Result<Vec<(Vec<u8>, Partition)>, CassandraError> {
        let mut out = Vec::with_capacity(self.index.len());
        for (key, offset) in &self.index {
            let mut r = Reader::new(&self.data);
            r.pos = *offset as usize;
            let mut partition = Partition::default();
            decode_partition_body(&mut r, &mut partition)?;
            out.push((key.clone(), partition));
        }
        Ok(out)
    }
}

fn decode_partition_body(
    r: &mut Reader<'_>,
    partition: &mut Partition,
) -> Result<(), CassandraError> {
    let _key = r.bytes()?;
    let deleted = r.u8()? == 1;
    if deleted {
        partition.partition_tombstone = Some(decode_cell(r)?);
    }
    let range_count = r.u32()?;
    for _ in 0..range_count {
        partition.range_tombstones.push(RangeTombstone {
            start: r.bytes()?.to_vec(),
            end: r.bytes()?.to_vec(),
            ts: r.i64()?,
            deleted_at: r.i64()?,
        });
    }
    let cell_count = r.u32()?;
    for _ in 0..cell_count {
        let clustering = r.bytes()?.to_vec();
        let column = r.string()?;
        let path = r.bytes()?.to_vec();
        let cell = decode_cell(r)?;
        partition
            .cells
            .insert(CellKey { clustering, column, path }, cell);
    }
    let static_count = r.u32()?;
    for _ in 0..static_count {
        let column = r.string()?;
        let path = r.bytes()?.to_vec();
        let cell = decode_cell(r)?;
        partition.static_cells.insert((column, path), cell);
    }
    Ok(())
}

fn encode_partition(out: &mut Vec<u8>, key: &[u8], p: &Partition) {
    put_bytes(out, key);
    match &p.partition_tombstone {
        Some(t) => {
            out.push(1);
            encode_cell(out, t);
        }
        None => out.push(0),
    }
    out.extend_from_slice(&(p.range_tombstones.len() as u32).to_be_bytes());
    for rt in &p.range_tombstones {
        put_bytes(out, &rt.start);
        put_bytes(out, &rt.end);
        out.extend_from_slice(&rt.ts.to_be_bytes());
        out.extend_from_slice(&rt.deleted_at.to_be_bytes());
    }
    out.extend_from_slice(&(p.cells.len() as u32).to_be_bytes());
    for (k, cell) in &p.cells {
        put_bytes(out, &k.clustering);
        put_str(out, &k.column);
        put_bytes(out, &k.path);
        encode_cell(out, cell);
    }
    out.extend_from_slice(&(p.static_cells.len() as u32).to_be_bytes());
    for ((column, path), cell) in &p.static_cells {
        put_str(out, column);
        put_bytes(out, path);
        encode_cell(out, cell);
    }
}

fn crc32(data: &[u8]) -> u32 {
    // Small table-free CRC32 (IEEE).
    let mut crc = 0xFFFF_FFFFu32;
    for byte in data {
        crc ^= *byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// Write an SSTable from already-merged partitions (sorted by key).
pub fn write_sstable(
    path: &Path,
    partitions: &[(Vec<u8>, Partition)],
    fp_chance: f64,
    created_at_ms: i64,
) -> Result<u64, CassandraError> {
    let keys: Vec<Vec<u8>> = partitions.iter().map(|(k, _)| k.clone()).collect();
    let bloom = BloomFilter::build(&keys, fp_chance);
    let mut out: Vec<u8> = Vec::new();
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&FORMAT_VERSION.to_be_bytes());
    let mut index = Vec::with_capacity(partitions.len());
    for (key, partition) in partitions {
        index.push((key.clone(), out.len() as u64));
        encode_partition(&mut out, key, partition);
    }
    let index_offset = out.len() as u64;
    out.extend_from_slice(&(index.len() as u32).to_be_bytes());
    for (key, offset) in &index {
        put_bytes(&mut out, key);
        out.extend_from_slice(&offset.to_be_bytes());
    }
    let bloom_offset = out.len() as u64;
    bloom.encode(&mut out);
    out.extend_from_slice(&index_offset.to_be_bytes());
    out.extend_from_slice(&bloom_offset.to_be_bytes());
    out.extend_from_slice(&created_at_ms.to_be_bytes());
    let crc = crc32(&out);
    out.extend_from_slice(&crc.to_be_bytes());
    let mut file = std::fs::File::create(path)
        .map_err(|e| CassandraError::Storage(format!("create {}: {e}", path.display())))?;
    file.write_all(&out)
        .map_err(|e| CassandraError::Storage(format!("write {}: {e}", path.display())))?;
    file.sync_all()
        .map_err(|e| CassandraError::Storage(format!("sync {}: {e}", path.display())))?;
    Ok(out.len() as u64)
}

// ---------------------------------------------------------------------------
// Memtable snapshot
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct Memtable {
    partitions: BTreeMap<Vec<u8>, Partition>,
    bytes: usize,
}

impl Memtable {
    fn apply(&mut self, mutation: &Mutation) {
        let p = self.partitions.entry(mutation.partition.clone()).or_default();
        if let Some(t) = &mutation.partition_tombstone {
            match &p.partition_tombstone {
                Some(existing) if !t.supersedes(existing) => {}
                _ => p.partition_tombstone = Some(t.clone()),
            }
        }
        for rt in &mutation.range_tombstones {
            if !p.range_tombstones.contains(rt) {
                p.range_tombstones.push(rt.clone());
            }
        }
        for op in &mutation.ops {
            if op.is_static {
                p.merge_static((op.key.column.clone(), op.key.path.clone()), op.cell.clone());
            } else {
                p.merge_cell(op.key.clone(), op.cell.clone());
            }
        }
        self.bytes += mutation.encode().len();
    }

    fn take(&mut self) -> BTreeMap<Vec<u8>, Partition> {
        self.bytes = 0;
        std::mem::take(&mut self.partitions)
    }
}

// ---------------------------------------------------------------------------
// Table store
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TableStats {
    pub partition_count: usize,
    pub sstable_count: usize,
    pub memtable_bytes: usize,
    pub disk_bytes: u64,
    pub read_count: u64,
    pub write_count: u64,
    pub flush_count: u64,
    pub compaction_count: u64,
}

/// One table's storage: memtable + SSTables + commit log.
pub struct TableStore {
    pub keyspace: String,
    pub table: String,
    pub id: Uuid,
    dir: PathBuf,
    config: StoreConfig,
    wal: Arc<DriveWal>,
    memtable: RwLock<Memtable>,
    sstables: RwLock<Vec<Arc<SSTable>>>,
    stats: RwLock<TableStats>,
    flush_seq: AtomicU64,
}

impl TableStore {
    pub async fn open(
        data_dir: &Path,
        keyspace: &str,
        table: &str,
        id: Uuid,
        config: StoreConfig,
        wal: Arc<DriveWal>,
    ) -> Result<Self, CassandraError> {
        let dir = data_dir.join("tables").join(keyspace).join(table);
        std::fs::create_dir_all(&dir)
            .map_err(|e| CassandraError::Storage(format!("create {}: {e}", dir.display())))?;
        let mut sstables = Vec::new();
        let mut entries: Vec<PathBuf> = std::fs::read_dir(&dir)
            .map_err(|e| CassandraError::Storage(e.to_string()))?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("sst"))
            .collect();
        entries.sort();
        for path in entries {
            let mut sstable = SSTable::open(&path)?;
            sstable.size_bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            sstables.push(Arc::new(sstable));
        }
        let store = Self {
            keyspace: keyspace.into(),
            table: table.into(),
            id,
            dir,
            config,
            wal,
            memtable: RwLock::new(Memtable::default()),
            sstables: RwLock::new(sstables),
            stats: RwLock::new(TableStats::default()),
            flush_seq: AtomicU64::new(0),
        };
        store.refresh_stats();
        Ok(store)
    }

    /// Restore memtable state from the commit log at boot.
    pub fn replay(&self, mutations: &[Mutation]) {
        let mut mt = self.memtable.write().expect("memtable");
        for m in mutations {
            if m.keyspace.eq_ignore_ascii_case(&self.keyspace)
                && m.table.eq_ignore_ascii_case(&self.table)
            {
                mt.apply(m);
            }
        }
    }

    pub fn memtable_bytes(&self) -> usize {
        self.memtable.read().expect("memtable").bytes
    }

    /// Apply a mutation locally (memtable), returning the WAL payload size.
    pub fn apply_local(&self, mutation: &Mutation) -> usize {
        let mut mt = self.memtable.write().expect("memtable");
        mt.apply(mutation);
        {
            let mut stats = self.stats.write().expect("stats");
            stats.write_count += 1;
        }
        mt.bytes
    }

    /// Append the mutation to the private commit log and wait for durability.
    ///
    /// Schema changes and `system_*` metadata still use this path; user rows do
    /// not acknowledge through it once the neutral commit service is wired.
    pub async fn append_durable(&self, mutation: &Mutation) -> Result<(), CassandraError> {
        let payload = mutation.encode();
        let stamp = (mutation.timestamp.max(0) as u64).saturating_mul(1_000);
        self.wal
            .append_durable(self.id, stamp, WalRecordType::Put, payload, None)
            .await
            .map_err(|e: StorageError| CassandraError::Storage(e.to_string()))?;
        Ok(())
    }

    /// Durable write: chosen durability path first, then the memtable.
    pub async fn write(
        &self,
        mutation: &Mutation,
        durable: RowDurability,
    ) -> Result<(), CassandraError> {
        let _ = self.durable_append(mutation, durable).await?;
        self.apply_local(mutation);
        Ok(())
    }

    /// Durable batch: every mutation is committed before any memtable apply.
    pub async fn write_all(
        &self,
        mutations: &[Mutation],
        durable: RowDurability,
    ) -> Result<Option<Committed>, CassandraError> {
        let mut last = None;
        for mutation in mutations {
            last = Some(self.durable_append(mutation, durable.clone()).await?);
        }
        for mutation in mutations {
            self.apply_local(mutation);
        }
        Ok(last)
    }

    async fn durable_append(
        &self,
        mutation: &Mutation,
        durable: RowDurability,
    ) -> Result<Committed, CassandraError> {
        match durable {
            RowDurability::PrivateWal => {
                self.append_durable(mutation).await?;
                Ok(synthetic_private_commit())
            }
            RowDurability::Commit {
                namespace,
                container,
                level,
                expected,
                idempotency,
                leadership,
                commit,
            } => {
                let request = CommitRequest {
                    namespace,
                    container,
                    key: mutation.partition.clone(),
                    mutation: CommitMutation::Put(mutation.encode()),
                    level,
                    idempotency,
                    expected,
                    leadership,
                };
                commit.commit(request).await.map_err(map_commit_error)
            }
        }
    }

    /// Rebuild memtable rows from committed catalog bytes (`030` restart case).
    pub fn replay_committed_rows(&self, rows: &[(Vec<u8>, Vec<u8>)]) {
        for (key, value) in rows {
            let mutation = match Mutation::decode(value) {
                Ok(mutation) => mutation,
                Err(_) => continue,
            };
            if mutation.keyspace.eq_ignore_ascii_case(&self.keyspace)
                && mutation.table.eq_ignore_ascii_case(&self.table)
                && mutation.partition == *key
            {
                let mut mt = self.memtable.write().expect("memtable");
                mt.apply(&mutation);
            }
        }
    }

    /// Flush the memtable when it crossed the configured threshold.
    pub fn maybe_flush(&self) -> Result<Option<PathBuf>, CassandraError> {
        if self.needs_flush() {
            self.flush()
        } else {
            Ok(None)
        }
    }

    pub fn needs_flush(&self) -> bool {
        self.memtable_bytes() >= self.config.memtable_flush_bytes
    }

    /// Flush the memtable to a new SSTable. Returns the path when data existed.
    pub fn flush(&self) -> Result<Option<PathBuf>, CassandraError> {
        let partitions: Vec<(Vec<u8>, Partition)> = {
            let mut mt = self.memtable.write().expect("memtable");
            mt.take().into_iter().collect()
        };
        if partitions.is_empty() {
            return Ok(None);
        }
        let seq = self.flush_seq.fetch_add(1, Ordering::SeqCst);
        let now = now_ms();
        let path = self
            .dir
            .join(format!("{}-{seq:08}-{now}.sst", self.id));
        let size = write_sstable(&path, &partitions, self.config.bloom_fp_chance, now)?;
        let mut sstable = SSTable::open(&path)?;
        sstable.size_bytes = size;
        self.sstables
            .write()
            .expect("sstables")
            .push(Arc::new(sstable));
        {
            let mut stats = self.stats.write().expect("stats");
            stats.flush_count += 1;
        }
        self.refresh_stats();
        Ok(Some(path))
    }

    /// Merge every SSTable (and the memtable) into one SSTable.
    pub fn compact(&self) -> Result<Option<PathBuf>, CassandraError> {
        self.flush()?;
        let sstables: Vec<Arc<SSTable>> = self.sstables.read().expect("sstables").clone();
        if sstables.len() <= 1 {
            return Ok(None);
        }
        let mut merged: BTreeMap<Vec<u8>, Partition> = BTreeMap::new();
        for sstable in &sstables {
            for (key, partition) in sstable.partitions()? {
                merged.entry(key).or_default().merge(&partition);
            }
        }
        let now = now_ms();
        let gc_grace_ms = 864_000_000i64; // table options refine this at call sites
        let partitions: Vec<(Vec<u8>, Partition)> = merged
            .into_iter()
            .map(|(k, p)| (k, compact_partition(p, now, gc_grace_ms)))
            .filter(|(_, p)| !p.cells.is_empty() || !p.static_cells.is_empty() || p.partition_tombstone.is_some())
            .collect();
        let seq = self.flush_seq.fetch_add(1, Ordering::SeqCst);
        let path = self
            .dir
            .join(format!("{}-{seq:08}-{now}.sst", self.id));
        write_sstable(&path, &partitions, self.config.bloom_fp_chance, now)?;
        // Swap atomically only after the new file is durable.
        let mut guard = self.sstables.write().expect("sstables");
        let old: Vec<PathBuf> = guard.iter().map(|s| s.path.clone()).collect();
        *guard = vec![Arc::new(SSTable::open(&path)?)];
        drop(guard);
        for path in old {
            let _ = std::fs::remove_file(path);
        }
        {
            let mut stats = self.stats.write().expect("stats");
            stats.compaction_count += 1;
        }
        self.refresh_stats();
        Ok(Some(path))
    }

    /// Read and merge one partition from every source.
    pub fn read_partition(
        &self,
        key: &[u8],
        now: i64,
        include_tombstones: bool,
    ) -> Result<Option<Partition>, CassandraError> {
        let mut found = false;
        let mut merged = Partition::default();
        {
            let mt = self.memtable.read().expect("memtable");
            if let Some(p) = mt.partitions.get(key) {
                merged.merge(p);
                found = true;
            }
        }
        let sstables = self.sstables.read().expect("sstables").clone();
        for sstable in &sstables {
            if let Some(p) = sstable.get(key)? {
                merged.merge(&p);
                found = true;
            }
        }
        if !found {
            return Ok(None);
        }
        {
            let mut stats = self.stats.write().expect("stats");
            stats.read_count += 1;
        }
        let visible = merged.visible(now, include_tombstones);
        if visible.cells.is_empty()
            && visible.static_cells.is_empty()
            && visible.partition_tombstone.is_none()
            && !include_tombstones
        {
            return Ok(None);
        }
        Ok(Some(visible))
    }

    /// All partitions in key order, merged across sources.
    pub fn scan(
        &self,
        now: i64,
        include_tombstones: bool,
    ) -> Result<Vec<(Vec<u8>, Partition)>, CassandraError> {
        let mut merged: BTreeMap<Vec<u8>, Partition> = BTreeMap::new();
        {
            let mt = self.memtable.read().expect("memtable");
            for (k, p) in &mt.partitions {
                merged.entry(k.clone()).or_default().merge(p);
            }
        }
        let sstables = self.sstables.read().expect("sstables").clone();
        for sstable in &sstables {
            for (k, p) in sstable.partitions()? {
                merged.entry(k).or_default().merge(&p);
            }
        }
        let mut out = Vec::with_capacity(merged.len());
        for (k, p) in merged {
            let visible = p.visible(now, include_tombstones);
            if visible.cells.is_empty()
                && visible.static_cells.is_empty()
                && visible.partition_tombstone.is_none()
                && !include_tombstones
            {
                continue;
            }
            out.push((k, visible));
        }
        {
            let mut stats = self.stats.write().expect("stats");
            stats.read_count += 1;
        }
        Ok(out)
    }

    /// Copy SSTables into `dir` (snapshot / backup).
    pub fn snapshot(&self, dir: &Path) -> Result<usize, CassandraError> {
        self.flush()?;
        std::fs::create_dir_all(dir)
            .map_err(|e| CassandraError::Storage(format!("create {}: {e}", dir.display())))?;
        let sstables = self.sstables.read().expect("sstables").clone();
        let mut copied = 0;
        for sstable in &sstables {
            let name = sstable
                .path
                .file_name()
                .ok_or_else(|| CassandraError::Storage("bad sstable path".into()))?;
            std::fs::copy(&sstable.path, dir.join(name)).map_err(|e| {
                CassandraError::Storage(format!("copy {}: {e}", sstable.path.display()))
            })?;
            copied += 1;
        }
        Ok(copied)
    }

    /// Drop all data for the table (TRUNCATE). Files are removed and the
    /// memtable cleared; the caller records the truncation in the commit log.
    pub fn truncate(&self) -> Result<(), CassandraError> {
        self.memtable.write().expect("memtable").partitions.clear();
        let mut guard = self.sstables.write().expect("sstables");
        let old: Vec<PathBuf> = guard.iter().map(|s| s.path.clone()).collect();
        guard.clear();
        drop(guard);
        for path in old {
            let _ = std::fs::remove_file(path);
        }
        self.refresh_stats();
        Ok(())
    }

    /// Directory holding this table's SSTables.
    pub fn data_dir(&self) -> &Path {
        &self.dir
    }

    pub fn stats(&self) -> TableStats {
        self.stats.read().expect("stats").clone()
    }

    fn refresh_stats(&self) {
        let partitions: usize = {
            let mt = self.memtable.read().expect("memtable");
            mt.partitions.len()
        };
        let (count, disk): (usize, u64) = {
            let sstables = self.sstables.read().expect("sstables");
            (
                sstables.iter().map(|s| s.partition_count()).sum(),
                sstables.iter().map(|s| s.size_bytes).sum(),
            )
        };
        let mem = self.memtable_bytes();
        let mut stats = self.stats.write().expect("stats");
        stats.partition_count = partitions + count;
        stats.sstable_count = self.sstables.read().map(|s| s.len()).unwrap_or(0);
        stats.memtable_bytes = mem;
        stats.disk_bytes = disk;
    }

    /// SSTable paths currently owned by this table.
    pub fn sstable_paths(&self) -> Vec<PathBuf> {
        self.sstables
            .read()
            .expect("sstables")
            .iter()
            .map(|s| s.path.clone())
            .collect()
    }
}

fn compact_partition(mut p: Partition, now: i64, gc_grace_ms: i64) -> Partition {
    p.cells.retain(|_, cell| {
        if cell.is_expired(now) {
            return false;
        }
        if cell.is_tombstone() {
            // Keep deletion markers until gc_grace has passed; dropping them
            // earlier could resurrect data on another replica.
            let deleted = cell.deleted_at.unwrap_or(now);
            return now - deleted < gc_grace_ms;
        }
        true
    });
    p.static_cells.retain(|_, cell| {
        if cell.is_expired(now) {
            return false;
        }
        if cell.is_tombstone() {
            let deleted = cell.deleted_at.unwrap_or(now);
            return now - deleted < gc_grace_ms;
        }
        true
    });
    if let Some(t) = &p.partition_tombstone {
        let deleted = t.deleted_at.unwrap_or(now);
        if now - deleted >= gc_grace_ms {
            p.partition_tombstone = None;
        }
    }
    p
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Open the node-wide Cassandra commit log. It reuses the product's
/// [`DriveWal`] with its own drive id, so sync mode, group commit, encryption
/// hooks and replay are the same code the rest of the node uses.
pub async fn open_commit_log(
    data_dir: &Path,
    node_id: &str,
    sync: SyncMode,
    metrics: Arc<WalMetrics>,
) -> Result<Arc<DriveWal>, CassandraError> {
    let path = data_dir.join("cassandra");
    std::fs::create_dir_all(&path)
        .map_err(|e| CassandraError::Storage(format!("create {}: {e}", path.display())))?;
    let wal = DriveWal::open(
        "cassandra".into(),
        path,
        sync,
        std::time::Duration::from_millis(2),
        1024 * 1024,
        node_id,
        metrics,
    )
    .await
    .map_err(|e| CassandraError::Storage(e.to_string()))?;
    Ok(Arc::new(wal))
}

/// Read all mutations from the commit log in LSN order.
pub async fn replay_commit_log(wal: &DriveWal) -> Result<Vec<Mutation>, CassandraError> {
    let records = wal
        .replay_all()
        .await
        .map_err(|e| CassandraError::Storage(e.to_string()))?;
    let mut out = Vec::new();
    for record in records {
        if record.ty != WalRecordType::Put {
            continue;
        }
        match Mutation::decode(&record.payload) {
            Ok(m) => out.push(m),
            Err(e) => {
                tracing::warn!(lsn = record.lsn, error = %e, "skipping undecodable Cassandra WAL record");
            }
        }
    }
    Ok(out)
}

/// Merge two partitions for reconciliation (used by read repair / tests).
pub fn merge_partitions(a: &Partition, b: &Partition) -> Partition {
    let mut out = a.clone();
    out.merge(b);
    out
}

/// Distinct keys present in a set of partitions (test helper).
pub fn cell_keys(p: &Partition) -> BTreeSet<CellKey> {
    p.cells.keys().cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_wal(dir: &Path) -> Arc<DriveWal> {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(open_commit_log(dir, "test-node", SyncMode::None, Arc::new(WalMetrics::default())))
            .unwrap()
    }

    fn mutation(key: &[u8], column: &str, value: &[u8], ts: i64) -> Mutation {
        let mut m = Mutation::new("ks", "t", key.to_vec(), ts);
        m.push(
            CellKey {
                clustering: vec![],
                column: column.into(),
                path: vec![],
            },
            Cell::value(value.to_vec(), ts, None),
            false,
        );
        m
    }

    fn store(dir: &Path) -> TableStore {
        TableStore::open(
            dir,
            "ks",
            "t",
            Uuid::new_v4(),
            StoreConfig {
                memtable_flush_bytes: 1024,
                ..StoreConfig::default()
            },
            temp_wal(dir),
        )
        .block()
        .unwrap()
    }

    trait Block {
        type Out;
        fn block(self) -> Self::Out;
    }
    impl<F: std::future::Future> Block for F {
        type Out = F::Output;
        fn block(self) -> Self::Out {
            tokio::runtime::Runtime::new().unwrap().block_on(self)
        }
    }

    #[test]
    fn last_write_wins_and_tombstones() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path());
        s.apply_local(&mutation(b"k", "a", b"old", 10));
        s.apply_local(&mutation(b"k", "a", b"new", 20));
        let p = s.read_partition(b"k", now_ms(), false).unwrap().unwrap();
        let key = CellKey {
            clustering: vec![],
            column: "a".into(),
            path: vec![],
        };
        assert_eq!(p.cells[&key].value.as_deref(), Some(b"new".as_slice()));

        let mut del = Mutation::new("ks", "t", b"k".to_vec(), 30);
        del.push(
            key.clone(),
            Cell::tombstone(30, now_ms()),
            false,
        );
        s.apply_local(&del);
        let p = s.read_partition(b"k", now_ms(), false).unwrap().unwrap();
        assert!(p.cells[&key].is_tombstone());

        // A newer value resurrects the cell.
        s.apply_local(&mutation(b"k", "a", b"newer", 40));
        let p = s.read_partition(b"k", now_ms(), false).unwrap().unwrap();
        assert_eq!(p.cells[&key].value.as_deref(), Some(b"newer".as_slice()));
    }

    #[test]
    fn ttl_cells_disappear_after_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path());
        let now = now_ms();
        let mut m = Mutation::new("ks", "t", b"k".to_vec(), 1);
        m.push(
            CellKey {
                clustering: vec![],
                column: "a".into(),
                path: vec![],
            },
            Cell::value(b"v".to_vec(), 1, Some(now - 1)),
            false,
        );
        s.apply_local(&m);
        assert!(s.read_partition(b"k", now, false).unwrap().is_none());
        assert!(
            s.read_partition(b"k", now - 10_000, false)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn flush_and_reopen_survives() {
        let dir = tempfile::tempdir().unwrap();
        let id = Uuid::new_v4();
        let s = TableStore::open(
            dir.path(),
            "ks",
            "t",
            id,
            StoreConfig::default(),
            temp_wal(dir.path()),
        )
        .block()
        .unwrap();
        for i in 0..100u32 {
            s.apply_local(&mutation(
                format!("k{i}").as_bytes(),
                "a",
                format!("v{i}").as_bytes(),
                i as i64,
            ));
        }
        assert!(s.flush().unwrap().is_some());
        assert_eq!(s.memtable_bytes(), 0);
        drop(s);
        let s2 = TableStore::open(
            dir.path(),
            "ks",
            "t",
            id,
            StoreConfig::default(),
            temp_wal(dir.path()),
        )
        .block()
        .unwrap();
        assert_eq!(s2.sstable_paths().len(), 1);
        let p = s2.read_partition(b"k42", now_ms(), false).unwrap().unwrap();
        assert!(!p.cells.is_empty());
    }

    #[test]
    fn compaction_drops_shadowed_cells() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path());
        s.apply_local(&mutation(b"k", "a", b"v1", 1));
        s.flush().unwrap();
        s.apply_local(&mutation(b"k", "a", b"v2", 2));
        s.flush().unwrap();
        s.apply_local(&mutation(b"other", "a", b"x", 3));
        s.flush().unwrap();
        assert_eq!(s.sstable_paths().len(), 3);
        s.compact().unwrap();
        assert_eq!(s.sstable_paths().len(), 1);
        let p = s.read_partition(b"k", now_ms(), false).unwrap().unwrap();
        let key = CellKey {
            clustering: vec![],
            column: "a".into(),
            path: vec![],
        };
        assert_eq!(p.cells[&key].value.as_deref(), Some(b"v2".as_slice()));
        assert_eq!(p.cells.len(), 1);
    }

    #[test]
    fn checksum_rejects_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.sst");
        write_sstable(
            &path,
            &[(b"k".to_vec(), Partition::default())],
            0.01,
            now_ms(),
        )
        .unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0xFF;
        std::fs::write(&path, bytes).unwrap();
        assert!(SSTable::open(&path).is_err());
    }

    #[test]
    fn mutation_binary_roundtrip() {
        let mut m = mutation(b"pk", "a", b"v", 7);
        m.push(
            CellKey {
                clustering: b"c".to_vec(),
                column: "m".into(),
                path: b"path".to_vec(),
            },
            Cell::tombstone(8, 9),
            true,
        );
        let bytes = m.encode();
        assert_eq!(Mutation::decode(&bytes).unwrap(), m);
    }
}
