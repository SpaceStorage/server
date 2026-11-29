//! Engine-tagged WAL records and LSN-ordered replay (`021` FR-080/FR-081;
//! data-model §7; R16).
//!
//! The engine reuses the `013` [`DriveWal`] and its `WalRecordType::Put` framing
//! **without changing the enum**. An engine record is a `TSW1` payload:
//!
//! ```text
//! magic "TSW1" | op u8 | version u16le | body
//! ```
//!
//! `op` is one of `Append | Rollup | Tombstone | CleanTombstones | RetentionDrop |
//! SnapshotMarker`. Phase 3 writes `Append`; the other op codes are decoded (so a
//! later phase's records are recognised) but not applied.
//!
//! A payload with an unknown magic or version is **quarantined and never
//! applied**. A torn trailing record is skipped by the `013` reader and reported
//! as `torn`. Replay is LSN-ordered and the record LSN is the sample's write
//! ordinal (`021` R6).

use spacestorage_storage::{DriveWal, DurableAck, WalRecordType};

use crate::model::sample::{Histogram, SampleValue};
use crate::model::series::Labels;

/// Engine payload magic (`021` data-model §7).
pub const TS_WAL_MAGIC: &[u8; 4] = b"TSW1";
/// Current engine payload version.
pub const TS_WAL_VERSION: u16 = 1;

/// The six engine operation tags (`021` T043).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum TsWalOp {
    Append = 1,
    Rollup = 2,
    Tombstone = 3,
    CleanTombstones = 4,
    RetentionDrop = 5,
    SnapshotMarker = 6,
}

impl TsWalOp {
    /// Every op the codec recognises.
    pub const ALL: [TsWalOp; 6] = [
        Self::Append,
        Self::Rollup,
        Self::Tombstone,
        Self::CleanTombstones,
        Self::RetentionDrop,
        Self::SnapshotMarker,
    ];

    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Append),
            2 => Some(Self::Rollup),
            3 => Some(Self::Tombstone),
            4 => Some(Self::CleanTombstones),
            5 => Some(Self::RetentionDrop),
            6 => Some(Self::SnapshotMarker),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Append => "append",
            Self::Rollup => "rollup",
            Self::Tombstone => "tombstone",
            Self::CleanTombstones => "clean_tombstones",
            Self::RetentionDrop => "retention_drop",
            Self::SnapshotMarker => "snapshot_marker",
        }
    }
}

/// One sample as it is encoded in an append body; the ordinal is the WAL LSN.
#[derive(Debug, Clone, PartialEq)]
pub struct WalSample {
    pub ts: i64,
    pub ordinal: u64,
    pub value: SampleValue,
}

/// The body of an `Append` record: one series' labels plus its samples.
#[derive(Debug, Clone, PartialEq)]
pub struct AppendBody {
    pub series_id: u64,
    pub labels: Labels,
    pub samples: Vec<WalSample>,
    /// Per-sample absolute TTL expiry, as `(sample_index, expires_at)` pairs.
    /// Empty is the common case and is not encoded at all, so a payload without
    /// a TTL table stays byte-identical to the pre-TTL format (`021` FR-054).
    pub ttl: Vec<(u32, i64)>,
    /// Per-sample trace exemplars, as `(sample_index, exemplar)` pairs. Empty
    /// unless the container opted into exemplar storage, so a container without
    /// the option keeps the pre-exemplar payload shape (`021` US7).
    pub exemplars: Vec<(u32, crate::model::sample::Exemplar)>,
}

impl AppendBody {
    pub fn new(series_id: u64, labels: Labels, samples: Vec<WalSample>) -> Self {
        Self {
            series_id,
            labels,
            samples,
            ttl: Vec::new(),
            exemplars: Vec::new(),
        }
    }

    /// Attach a per-sample expiry table (`021` FR-054).
    pub fn with_ttl(mut self, ttl: Vec<(u32, i64)>) -> Self {
        self.ttl = ttl;
        self
    }

    /// Attach a per-sample exemplar table (`021` US7).
    pub fn with_exemplars(mut self, exemplars: Vec<(u32, crate::model::sample::Exemplar)>) -> Self {
        self.exemplars = exemplars;
        self
    }

    /// The expiry of sample `index`, if it was written with a TTL.
    pub fn expiry(&self, index: usize) -> Option<i64> {
        self.ttl
            .iter()
            .find(|(at, _)| *at as usize == index)
            .map(|(_, expires_at)| *expires_at)
    }

    /// The exemplar of sample `index`, if one was written with it.
    pub fn exemplar(&self, index: usize) -> Option<&crate::model::sample::Exemplar> {
        self.exemplars
            .iter()
            .find(|(at, _)| *at as usize == index)
            .map(|(_, exemplar)| exemplar)
    }
}

/// The result of decoding one engine payload.
#[derive(Debug, Clone, PartialEq)]
pub enum DecodedPayload {
    /// An append body ready to replay into the MemTable.
    Append(AppendBody),
    /// A recognised op whose body belongs to a later phase.
    Opaque { op: TsWalOp, body: Vec<u8> },
    /// Unknown magic/version or a malformed body — never applied.
    Quarantined { reason: String },
}

/// Encode `magic | op | version | body` (`021` data-model §7).
pub fn encode_payload(op: TsWalOp, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(7 + body.len());
    out.extend_from_slice(TS_WAL_MAGIC);
    out.push(op as u8);
    out.extend_from_slice(&TS_WAL_VERSION.to_le_bytes());
    out.extend_from_slice(body);
    out
}

/// Encode an append body into a full payload.
pub fn encode_append(append: &AppendBody) -> Vec<u8> {
    encode_payload(TsWalOp::Append, &encode_append_body(append))
}

/// Encode a rollup (downsample) body into a full payload (`021` T088/FR-118).
///
/// The body is the same append body — labels and samples — because a materialized
/// rollup sample *is* a sample of a series that carries the reserved
/// `resolution` label; only the op tag distinguishes the producer.
pub fn encode_rollup(append: &AppendBody) -> Vec<u8> {
    encode_payload(TsWalOp::Rollup, &encode_append_body(append))
}

/// Encode just the append body (no header).
pub fn encode_append_body(append: &AppendBody) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&append.series_id.to_le_bytes());
    out.extend_from_slice(&(append.labels.len() as u16).to_le_bytes());
    for (name, value) in append.labels.iter() {
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&(value.len() as u32).to_le_bytes());
        out.extend_from_slice(value.as_bytes());
    }
    out.extend_from_slice(&(append.samples.len() as u32).to_le_bytes());
    for sample in &append.samples {
        out.extend_from_slice(&sample.ts.to_le_bytes());
        out.extend_from_slice(&sample.ordinal.to_le_bytes());
        encode_value(&mut out, &sample.value);
    }
    // A TTL table is appended only when non-empty, so the common payload keeps
    // its original shape and an older reader stops exactly after the samples.
    // When an exemplar table follows, the TTL count is written even if empty, so
    // the two tables stay distinguishable.
    if !append.ttl.is_empty() || !append.exemplars.is_empty() {
        out.extend_from_slice(&(append.ttl.len() as u32).to_le_bytes());
        for (index, expires_at) in &append.ttl {
            out.extend_from_slice(&index.to_le_bytes());
            out.extend_from_slice(&expires_at.to_le_bytes());
        }
        if !append.exemplars.is_empty() {
            out.extend_from_slice(&(append.exemplars.len() as u32).to_le_bytes());
            for (index, exemplar) in &append.exemplars {
                out.extend_from_slice(&index.to_le_bytes());
                encode_exemplar(&mut out, exemplar);
            }
        }
    }
    out
}

/// Encode one exemplar: labels, value, timestamp and optional trace id.
fn encode_exemplar(out: &mut Vec<u8>, exemplar: &crate::model::sample::Exemplar) {
    out.extend_from_slice(&(exemplar.labels.len() as u16).to_le_bytes());
    for (name, value) in exemplar.labels.iter() {
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&(value.len() as u32).to_le_bytes());
        out.extend_from_slice(value.as_bytes());
    }
    out.extend_from_slice(&exemplar.ts.to_le_bytes());
    out.extend_from_slice(&exemplar.value.to_bits().to_le_bytes());
    match &exemplar.trace_id {
        None => out.push(0),
        Some(trace_id) => {
            out.push(1);
            out.extend_from_slice(&(trace_id.len() as u32).to_le_bytes());
            out.extend_from_slice(trace_id.as_bytes());
        }
    }
}

/// Encode one sample value for the WAL and the part value column (`021`
/// data-model §4). One codec, so the two artifacts cannot disagree.
pub fn encode_sample_value(value: &SampleValue) -> Vec<u8> {
    let mut out = Vec::new();
    encode_value(&mut out, value);
    out
}

/// Decode one [`encode_sample_value`] payload.
pub fn decode_sample_value(bytes: &[u8]) -> Result<SampleValue, String> {
    let mut reader = Reader::new(bytes);
    let value = reader.value()?;
    if reader.at != bytes.len() {
        return Err(format!("{} trailing value bytes", bytes.len() - reader.at));
    }
    Ok(value)
}

/// Encode one value plus its optional exemplar for the part value column
/// (`021` US7/T188).
///
/// A value without an exemplar is byte-identical to [`encode_sample_value`], so
/// a container that never opts in keeps the pre-exemplar part layout.
pub fn encode_sample_value_with_exemplar(
    value: &SampleValue,
    exemplar: Option<&crate::model::sample::Exemplar>,
) -> Vec<u8> {
    let mut out = Vec::new();
    encode_value(&mut out, value);
    if let Some(exemplar) = exemplar {
        out.push(1);
        encode_exemplar(&mut out, exemplar);
    }
    out
}

/// Decode one [`encode_sample_value_with_exemplar`] payload back into the value
/// and its optional exemplar.
pub fn decode_sample_value_with_exemplar(
    bytes: &[u8],
) -> Result<(SampleValue, Option<crate::model::sample::Exemplar>), String> {
    let mut reader = Reader::new(bytes);
    let value = reader.value()?;
    let exemplar = if reader.at == bytes.len() {
        None
    } else {
        match reader.u8()? {
            1 => Some(decode_exemplar(&mut reader)?),
            other => return Err(format!("unknown exemplar tag {other}")),
        }
    };
    if reader.at != bytes.len() {
        return Err(format!("{} trailing value bytes", bytes.len() - reader.at));
    }
    Ok((value, exemplar))
}

fn encode_value(out: &mut Vec<u8>, value: &SampleValue) {
    match value {
        SampleValue::F64(number) => {
            out.push(1);
            out.extend_from_slice(&number.to_bits().to_le_bytes());
        }
        SampleValue::I64(number) => {
            out.push(2);
            out.extend_from_slice(&number.to_le_bytes());
        }
        SampleValue::Bool(flag) => {
            out.push(3);
            out.push(u8::from(*flag));
        }
        SampleValue::Str(text) => {
            out.push(4);
            out.extend_from_slice(&(text.len() as u32).to_le_bytes());
            out.extend_from_slice(text.as_bytes());
        }
        SampleValue::Histogram(histogram) => {
            out.push(5);
            let encoded =
                spacestorage_codec::encoding::plain::encode_histogram(&histogram_value(histogram));
            out.extend_from_slice(&(encoded.len() as u32).to_le_bytes());
            out.extend_from_slice(&encoded);
        }
        SampleValue::Stale => out.push(6),
    }
}

/// The codec-owned view of a model histogram: the structured `plain` encoding
/// owns the bytes, so the WAL and the part value column cannot disagree.
fn histogram_value(histogram: &Histogram) -> spacestorage_codec::encoding::plain::HistogramValue {
    spacestorage_codec::encoding::plain::HistogramValue {
        count: histogram.count,
        sum: histogram.sum,
        schema: histogram.schema,
        zero_threshold: histogram.zero_threshold,
        zero_count: histogram.zero_count,
        positive_spans: histogram.positive_spans.clone(),
        positive_deltas: histogram.positive_deltas.clone(),
        negative_spans: histogram.negative_spans.clone(),
        negative_deltas: histogram.negative_deltas.clone(),
    }
}

fn from_histogram_value(value: spacestorage_codec::encoding::plain::HistogramValue) -> Histogram {
    Histogram {
        count: value.count,
        sum: value.sum,
        schema: value.schema,
        zero_threshold: value.zero_threshold,
        zero_count: value.zero_count,
        positive_spans: value.positive_spans,
        positive_deltas: value.positive_deltas,
        negative_spans: value.negative_spans,
        negative_deltas: value.negative_deltas,
    }
}

/// Decode one engine payload; an unknown magic or version is quarantined.
pub fn decode_payload(payload: &[u8]) -> DecodedPayload {
    if payload.len() < 7 {
        return DecodedPayload::Quarantined {
            reason: format!("payload shorter than header ({} bytes)", payload.len()),
        };
    }
    if &payload[0..4] != TS_WAL_MAGIC {
        return DecodedPayload::Quarantined {
            reason: format!("unknown magic {:?}", &payload[0..4]),
        };
    }
    let Some(op) = TsWalOp::from_u8(payload[4]) else {
        return DecodedPayload::Quarantined {
            reason: format!("unknown op tag {}", payload[4]),
        };
    };
    let version = u16::from_le_bytes([payload[5], payload[6]]);
    if version != TS_WAL_VERSION {
        return DecodedPayload::Quarantined {
            reason: format!("unsupported version {version}"),
        };
    }
    let body = &payload[7..];
    // `Append` and `Rollup` carry the same body shape: an acknowledged rollup
    // write must replay into the MemTable exactly like a raw append (`021`
    // T088), so it decodes to the same applied payload.
    if !matches!(op, TsWalOp::Append | TsWalOp::Rollup) {
        return DecodedPayload::Opaque {
            op,
            body: body.to_vec(),
        };
    }
    match decode_append_body(body) {
        Ok(append) => DecodedPayload::Append(append),
        Err(reason) => DecodedPayload::Quarantined {
            reason: format!("malformed append body: {reason}"),
        },
    }
}

/// Decode an append body, refusing a truncated or inconsistent one.
pub fn decode_append_body(body: &[u8]) -> Result<AppendBody, String> {
    let mut reader = Reader::new(body);
    let series_id = reader.u64()?;
    let label_count = reader.u16()? as usize;
    let mut pairs = Vec::with_capacity(label_count);
    for _ in 0..label_count {
        let name_len = reader.u16()? as usize;
        let name = reader.str(name_len)?;
        let value_len = reader.u32()? as usize;
        let value = reader.str(value_len)?;
        pairs.push((name, value));
    }
    let labels = Labels::new(pairs).map_err(|error| error.to_string())?;
    let sample_count = reader.u32()? as usize;
    let mut samples = Vec::with_capacity(sample_count);
    for _ in 0..sample_count {
        let ts = reader.i64()?;
        let ordinal = reader.u64()?;
        let value = reader.value()?;
        samples.push(WalSample { ts, ordinal, value });
    }
    let mut ttl = Vec::new();
    let mut exemplars = Vec::new();
    if reader.remaining() > 0 {
        let count = reader.u32()? as usize;
        ttl.reserve(count);
        for _ in 0..count {
            let index = reader.u32()?;
            let expires_at = reader.i64()?;
            if index as usize >= samples.len() {
                return Err(format!("ttl entry names sample {index} of {sample_count}"));
            }
            ttl.push((index, expires_at));
        }
        if reader.remaining() > 0 {
            let count = reader.u32()? as usize;
            exemplars.reserve(count);
            for _ in 0..count {
                let index = reader.u32()?;
                if index as usize >= samples.len() {
                    return Err(format!(
                        "exemplar entry names sample {index} of {sample_count}"
                    ));
                }
                exemplars.push((index, decode_exemplar(&mut reader)?));
            }
        }
        if reader.remaining() != 0 {
            return Err(format!("{} trailing TTL bytes", reader.remaining()));
        }
    }
    Ok(AppendBody {
        series_id,
        labels,
        samples,
        ttl,
        exemplars,
    })
}

/// Decode one exemplar written by [`encode_exemplar`].
fn decode_exemplar(reader: &mut Reader<'_>) -> Result<crate::model::sample::Exemplar, String> {
    let label_count = reader.u16()? as usize;
    let mut pairs = Vec::with_capacity(label_count);
    for _ in 0..label_count {
        let name_len = reader.u16()? as usize;
        let name = reader.str(name_len)?;
        let value_len = reader.u32()? as usize;
        let value = reader.str(value_len)?;
        pairs.push((name, value));
    }
    let labels = Labels::new(pairs).map_err(|error| error.to_string())?;
    let ts = reader.i64()?;
    let value = f64::from_bits(reader.u64()?);
    let trace_id = match reader.u8()? {
        0 => None,
        1 => {
            let length = reader.u32()? as usize;
            Some(reader.str(length)?)
        }
        other => return Err(format!("unknown exemplar trace-id tag {other}")),
    };
    Ok(crate::model::sample::Exemplar {
        labels,
        ts,
        value,
        trace_id,
    })
}

/// Encode the body of a `Tombstone` record (`021` FR-121; T140).
///
/// `series = None` means "every series", encoded as `u64::MAX` (a real series id
/// is a hash value, never `u64::MAX` for a metric label set).
pub fn encode_tombstone_body(series: Option<u64>, deleted_through: i64) -> Vec<u8> {
    let mut out = Vec::with_capacity(16);
    out.extend_from_slice(&series.unwrap_or(u64::MAX).to_le_bytes());
    out.extend_from_slice(&deleted_through.to_le_bytes());
    out
}

/// Decode a `Tombstone` body back to `(series, deleted_through)`.
pub fn decode_tombstone_body(body: &[u8]) -> Result<(Option<u64>, i64), String> {
    let mut reader = Reader::new(body);
    let raw = reader.u64()?;
    let deleted_through = reader.i64()?;
    if reader.remaining() != 0 {
        return Err(format!("{} trailing tombstone bytes", reader.remaining()));
    }
    Ok((
        if raw == u64::MAX { None } else { Some(raw) },
        deleted_through,
    ))
}

/// Encode the body of a `CleanTombstones` record (`021` FR-121; T162).
///
/// The record carries the highest `deleted_through` the cleanup covered: replay
/// marks the tombstones at or below it cleaned without re-running the file
/// rewrite, which is idempotent because the hidden rows are already gone.
pub fn encode_clean_tombstones_body(deleted_through: i64) -> Vec<u8> {
    deleted_through.to_le_bytes().to_vec()
}

/// Decode a `CleanTombstones` body.
pub fn decode_clean_tombstones_body(body: &[u8]) -> Result<i64, String> {
    let mut reader = Reader::new(body);
    let value = reader.i64()?;
    if reader.remaining() != 0 {
        return Err(format!(
            "{} trailing clean-tombstones bytes",
            reader.remaining()
        ));
    }
    Ok(value)
}

/// The body of a `RetentionDrop` record: the partition epochs that were dropped
/// and the clock reading that selected them (`021` FR-031/FR-050; T139).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetentionDropBody {
    pub epochs: Vec<i64>,
    pub dropped_at_ms: i64,
}

/// Encode a `RetentionDrop` body.
pub fn encode_retention_drop_body(body: &RetentionDropBody) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + body.epochs.len() * 8);
    out.extend_from_slice(&body.dropped_at_ms.to_le_bytes());
    out.extend_from_slice(&(body.epochs.len() as u32).to_le_bytes());
    for epoch in &body.epochs {
        out.extend_from_slice(&epoch.to_le_bytes());
    }
    out
}

/// Decode a `RetentionDrop` body.
pub fn decode_retention_drop_body(body: &[u8]) -> Result<RetentionDropBody, String> {
    let mut reader = Reader::new(body);
    let dropped_at_ms = reader.i64()?;
    let count = reader.u32()? as usize;
    let mut epochs = Vec::with_capacity(count);
    for _ in 0..count {
        epochs.push(reader.i64()?);
    }
    if reader.remaining() != 0 {
        return Err(format!(
            "{} trailing retention-drop bytes",
            reader.remaining()
        ));
    }
    Ok(RetentionDropBody {
        epochs,
        dropped_at_ms,
    })
}

struct Reader<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, at: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.at)
    }

    fn take(&mut self, count: usize) -> Result<&'a [u8], String> {
        if self.at + count > self.data.len() {
            return Err(format!("truncated body at {}: need {count} bytes", self.at));
        }
        let slice = &self.data[self.at..self.at + count];
        self.at += count;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, String> {
        let bytes = self.take(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn u32(&mut self) -> Result<u32, String> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes(bytes.try_into().expect("4 bytes")))
    }

    fn u64(&mut self) -> Result<u64, String> {
        let bytes = self.take(8)?;
        Ok(u64::from_le_bytes(bytes.try_into().expect("8 bytes")))
    }

    fn i64(&mut self) -> Result<i64, String> {
        Ok(self.u64()? as i64)
    }

    fn str(&mut self, length: usize) -> Result<String, String> {
        let bytes = self.take(length)?;
        String::from_utf8(bytes.to_vec()).map_err(|error| error.to_string())
    }

    fn value(&mut self) -> Result<SampleValue, String> {
        match self.u8()? {
            1 => Ok(SampleValue::F64(f64::from_bits(self.u64()?))),
            2 => Ok(SampleValue::I64(self.i64()?)),
            3 => Ok(SampleValue::Bool(self.u8()? != 0)),
            4 => {
                let length = self.u32()? as usize;
                Ok(SampleValue::string(self.str(length)?))
            }
            5 => {
                let length = self.u32()? as usize;
                let raw = self.take(length)?;
                let value = spacestorage_codec::encoding::plain::decode_histogram(raw)
                    .map_err(|error| error.to_string())?;
                Ok(SampleValue::histogram_value(from_histogram_value(value)))
            }
            6 => Ok(SampleValue::Stale),
            other => Err(format!("unknown sample kind {other}")),
        }
    }
}

/// The result of replaying WAL segment bytes through the `013` reader.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScanResult {
    /// Appends in LSN order, paired with the record LSN that is their write
    /// ordinal.
    pub applied: Vec<(u64, AppendBody)>,
    /// Engine payloads that were quarantined, with the reason.
    pub quarantined: Vec<String>,
    /// Torn trailing frames the `013` reader skipped.
    pub torn: u64,
    /// The highest LSN seen in the segment.
    pub max_lsn: u64,
}

/// Replay segment bytes: `013` framing first, then the engine payload tag.
///
/// An unknown magic or version and a malformed body are collected in
/// `quarantined` and never reach `applied`. A torn tail is skipped by the `013`
/// reader and reported.
pub fn scan_segment(data: &[u8], drive_id: &str) -> Result<ScanResult, String> {
    let (records, torn) = spacestorage_storage::wal::replay_segment(data, drive_id)
        .map_err(|error| error.to_string())?;
    let mut result = ScanResult {
        torn,
        ..ScanResult::default()
    };
    for record in records {
        result.max_lsn = result.max_lsn.max(record.lsn);
        if record.ty != WalRecordType::Put {
            result.quarantined.push(format!(
                "lsn {}: non-engine record type {:?}",
                record.lsn, record.ty
            ));
            continue;
        }
        match decode_payload(&record.payload) {
            DecodedPayload::Append(body) => result.applied.push((record.lsn, body)),
            DecodedPayload::Opaque { .. } => {}
            DecodedPayload::Quarantined { reason } => {
                result
                    .quarantined
                    .push(format!("lsn {}: {reason}", record.lsn));
            }
        }
    }
    Ok(result)
}

/// Append one series' samples and return the durable ack, whose LSN is the write
/// ordinal (`021` FR-080).
///
/// The caller runs this on the blocking pool; the function never awaits.
pub fn append_series_durable(
    wal: &DriveWal,
    container_id: uuid::Uuid,
    stamp: u64,
    append: &AppendBody,
) -> Result<DurableAck, String> {
    wal.append_durable_blocking(
        container_id,
        stamp,
        WalRecordType::Put,
        encode_append(append),
        None,
    )
    .map_err(|error| error.to_string())
}

/// Append one rollup body durably with the `Rollup` op tag (`021` T088).
///
/// Runs on the blocking pool, like every other fsync site.
pub fn append_rollup_durable(
    wal: &DriveWal,
    container_id: uuid::Uuid,
    stamp: u64,
    append: &AppendBody,
) -> Result<DurableAck, String> {
    wal.append_durable_blocking(
        container_id,
        stamp,
        WalRecordType::Put,
        encode_rollup(append),
        None,
    )
    .map_err(|error| error.to_string())
}

/// Whether the covered WAL prefix may be truncated (`021` FR-080/§8).
///
/// The prefix is only dropped once a part covering `flushed_lsn` is **durable**.
/// Phase 3 has no parts, so this returns `truncated = false` and the WAL keeps
/// every acknowledged append for replay (T044).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TruncationOutcome {
    pub covered_lsn: u64,
    pub truncated: bool,
    pub reason: String,
}

/// Decide (and, when safe, describe) the truncation of the covered prefix.
pub fn truncate_covered_prefix(
    flushed_lsn: u64,
    durable_lsn: u64,
    durable_part_exists: bool,
) -> TruncationOutcome {
    if !durable_part_exists {
        return TruncationOutcome {
            covered_lsn: flushed_lsn,
            truncated: false,
            reason: "no durable part covers the flushed prefix".into(),
        };
    }
    if flushed_lsn > durable_lsn {
        return TruncationOutcome {
            covered_lsn: flushed_lsn,
            truncated: false,
            reason: format!("flushed lsn {flushed_lsn} is not durable (durable {durable_lsn})"),
        };
    }
    TruncationOutcome {
        covered_lsn: flushed_lsn,
        truncated: true,
        reason: "covered prefix is durable".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::sample::SampleValue;

    fn labels(pairs: &[(&str, &str)]) -> Labels {
        Labels::new(
            pairs
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).to_string())),
        )
        .unwrap()
    }

    fn body() -> AppendBody {
        AppendBody::new(
            0xfeed,
            labels(&[("__name__", "m"), ("host", "h1")]),
            vec![
                WalSample {
                    ts: 10,
                    ordinal: 7,
                    value: SampleValue::F64(1.5),
                },
                WalSample {
                    ts: 20,
                    ordinal: 7,
                    value: SampleValue::Stale,
                },
            ],
        )
    }

    #[test]
    fn the_payload_tag_is_tsw1_plus_op_plus_version() {
        let payload = encode_append(&body());
        assert_eq!(&payload[0..4], b"TSW1");
        assert_eq!(payload[4], TsWalOp::Append as u8);
        assert_eq!(u16::from_le_bytes([payload[5], payload[6]]), 1);
        assert_eq!(TS_WAL_VERSION, 1);

        // Every op tag round-trips through the header.
        for op in TsWalOp::ALL {
            let payload = encode_payload(op, b"body");
            let decoded = decode_payload(&payload);
            match op {
                TsWalOp::Append => {
                    // `body` is not a valid append body, so it is quarantined,
                    // but the op tag itself was recognised.
                    assert!(matches!(decoded, DecodedPayload::Quarantined { .. }));
                }
                TsWalOp::Rollup => {
                    // Rollup reuses the append body (`021` T088), so a valid one
                    // replays; `body` is not, so it is quarantined.
                    assert!(matches!(decoded, DecodedPayload::Quarantined { .. }));
                }
                other => assert_eq!(
                    decoded,
                    DecodedPayload::Opaque {
                        op: other,
                        body: b"body".to_vec()
                    }
                ),
            }
        }
        assert_eq!(TsWalOp::ALL.len(), 6);
    }

    /// T088 (`021` FR-118): a rollup record carries the append body under the
    /// `Rollup` tag and decodes back to an applied payload, so an acknowledged
    /// downsample write replays after a restart.
    #[test]
    fn a_rollup_record_round_trips_as_an_applied_body() {
        let rollup = AppendBody::new(
            7,
            labels(&[("__name__", "m:sum"), ("host", "h1"), ("resolution", "5m")]),
            vec![WalSample {
                ts: 60_000,
                ordinal: 3,
                value: SampleValue::F64(9.0),
            }],
        );
        let payload = encode_rollup(&rollup);
        assert_eq!(payload[4], TsWalOp::Rollup as u8);
        assert_eq!(decode_payload(&payload), DecodedPayload::Append(rollup));
    }

    #[test]
    fn an_append_body_round_trips_every_sample_kind() {
        let append = AppendBody::new(
            42,
            labels(&[("__name__", "m")]),
            vec![
                WalSample {
                    ts: -1,
                    ordinal: 1,
                    value: SampleValue::F64(-0.0),
                },
                WalSample {
                    ts: 2,
                    ordinal: 2,
                    value: SampleValue::I64(-9),
                },
                WalSample {
                    ts: 3,
                    ordinal: 3,
                    value: SampleValue::Bool(true),
                },
                WalSample {
                    ts: 4,
                    ordinal: 4,
                    value: SampleValue::string("hi"),
                },
                WalSample {
                    ts: 5,
                    ordinal: 5,
                    value: SampleValue::Stale,
                },
                WalSample {
                    ts: 6,
                    ordinal: 6,
                    value: SampleValue::histogram_value(Histogram {
                        count: 2,
                        sum: 3.0,
                        schema: 1,
                        zero_threshold: 0.001,
                        zero_count: 0,
                        positive_spans: vec![(0, 2)],
                        positive_deltas: vec![1, -1],
                        negative_spans: vec![],
                        negative_deltas: vec![],
                    }),
                },
            ],
        );
        let decoded = decode_payload(&encode_append(&append));
        assert_eq!(decoded, DecodedPayload::Append(append));
    }

    #[test]
    fn an_unknown_magic_or_version_is_quarantined_and_never_applied() {
        let encoded = encode_append(&body());
        let mut bad_magic = encoded.clone();
        bad_magic[0] = b'X';
        let magic = decode_payload(&bad_magic);
        assert!(matches!(
            &magic,
            DecodedPayload::Quarantined { reason } if reason.contains("unknown magic")
        ));

        let mut bad_version = encoded.clone();
        bad_version[5] = 9;
        let version = decode_payload(&bad_version);
        assert!(matches!(
            &version,
            DecodedPayload::Quarantined { reason } if reason.contains("unsupported version 9")
        ));

        // A short payload and an unknown op tag are quarantined too.
        assert!(matches!(
            decode_payload(b"TS"),
            DecodedPayload::Quarantined { .. }
        ));
        let mut bad_op = encoded.clone();
        bad_op[4] = 99;
        assert!(matches!(
            decode_payload(&bad_op),
            DecodedPayload::Quarantined { reason } if reason.contains("unknown op tag 99")
        ));

        // A truncated append body is quarantined, never half-applied.
        let short = &encoded[..encoded.len() - 3];
        assert!(matches!(
            decode_payload(short),
            DecodedPayload::Quarantined { reason } if reason.contains("malformed append body")
        ));
    }

    #[test]
    fn a_torn_trailing_record_is_skipped_and_the_prefix_applies() {
        let container = uuid::Uuid::nil();
        let mut data = spacestorage_storage::wal::encode_segment_header(1, "default", "n1");
        for (lsn, append) in [(1u64, body()), (2, body())] {
            let record = spacestorage_storage::WalRecord {
                lsn,
                container_id: container,
                stamp: 0,
                ty: WalRecordType::Put,
                payload: encode_append(&append),
            };
            data.extend_from_slice(&spacestorage_storage::wal::encode_record(&record));
        }
        // A torn tail: a length header plus three bytes.
        data.extend_from_slice(&[1, 2, 3]);

        let scan = scan_segment(&data, "default").unwrap();
        assert_eq!(scan.applied.len(), 2);
        assert_eq!(scan.torn, 1);
        assert!(scan.quarantined.is_empty());
        assert_eq!(scan.max_lsn, 2);
        // The record LSN is the ordinal stored on every sample.
        assert_eq!(scan.applied[0].1.samples[0].ordinal, 7);
    }

    #[test]
    fn a_quarantined_record_does_not_block_the_rest_of_the_segment() {
        let container = uuid::Uuid::nil();
        let mut data = spacestorage_storage::wal::encode_segment_header(1, "default", "n1");
        let bad = spacestorage_storage::WalRecord {
            lsn: 1,
            container_id: container,
            stamp: 0,
            ty: WalRecordType::Put,
            payload: b"NOT-TSW1-payload".to_vec(),
        };
        let good = spacestorage_storage::WalRecord {
            lsn: 2,
            container_id: container,
            stamp: 0,
            ty: WalRecordType::Put,
            payload: encode_append(&body()),
        };
        for record in [bad, good] {
            data.extend_from_slice(&spacestorage_storage::wal::encode_record(&record));
        }
        let scan = scan_segment(&data, "default").unwrap();
        assert_eq!(scan.applied.len(), 1);
        assert_eq!(scan.quarantined.len(), 1);
        assert!(scan.quarantined[0].contains("lsn 1"));
    }

    #[test]
    fn the_covered_prefix_is_only_truncated_behind_a_durable_part() {
        let guarded = truncate_covered_prefix(5, 5, false);
        assert!(!guarded.truncated);
        assert!(guarded.reason.contains("no durable part"));

        let not_durable = truncate_covered_prefix(9, 5, true);
        assert!(!not_durable.truncated);
        assert!(not_durable.reason.contains("not durable"));

        let safe = truncate_covered_prefix(5, 9, true);
        assert!(safe.truncated);
        assert_eq!(safe.covered_lsn, 5);
    }

    /// Fsync on the blocking pool: the append runs off the async worker and the
    /// seam records it (T056).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_wal_append_and_truncation_run_on_the_blocking_pool() {
        let dir = tempfile::tempdir().unwrap();
        let metrics = std::sync::Arc::new(spacestorage_storage::WalMetrics::default());
        let wal = DriveWal::open(
            "default".into(),
            dir.path().to_path_buf(),
            spacestorage_storage::wal::SyncMode::Fdatasync,
            std::time::Duration::from_millis(2),
            1024 * 1024,
            "n1",
            metrics,
        )
        .await
        .unwrap();

        let seam = crate::blocking::SeamLog::new();
        let worker = std::thread::current().id();
        let append = body();
        let wal_for_task = std::sync::Arc::new(wal);
        let ack = crate::blocking::offload(&seam, "wal_append", {
            let wal = std::sync::Arc::clone(&wal_for_task);
            move || append_series_durable(&wal, uuid::Uuid::nil(), 0, &append)
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(ack.lsn, 1);
        assert!(seam.all_off_worker());
        assert!(
            seam.threads()
                .iter()
                .all(|thread| *thread != format!("{worker:?}"))
        );

        let truncation = crate::blocking::offload(&seam, "wal_truncate", move || {
            truncate_covered_prefix(ack.lsn, ack.lsn, false)
        })
        .await
        .unwrap();
        assert!(!truncation.truncated);

        // The appended record is readable by the `013` replay path.
        let records = wal_for_task.replay_all().await.unwrap();
        assert_eq!(records.len(), 1);
        let scan = scan_segment(
            &{
                let mut bytes =
                    spacestorage_storage::wal::encode_segment_header(1, "default", "n1");
                bytes.extend_from_slice(&spacestorage_storage::wal::encode_record(&records[0]));
                bytes
            },
            "default",
        )
        .unwrap();
        assert_eq!(scan.applied.len(), 1);
        assert_eq!(seam.len(), 2);
    }
}
