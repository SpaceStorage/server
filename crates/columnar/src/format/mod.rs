//! Output formats (`025` Phase 17): Native, RowBinary, CSV, TSV, JSONEachRow.
//!
//! Format bytes are produced here, never in a handler: the handler chooses a
//! format and writes what this module returns. Row formats stream with a bounded
//! buffer (`max_format_buffer_bytes`, default 1 MiB), honour cancellation at
//! every row and stop at the first sink error (client disconnect), so a partial
//! row is never followed by a silent success.

pub mod csv;
pub mod jsoneachrow;
pub mod native;
pub mod rowbinary;
pub mod tsv;

use spacestorage_query::capability::{ColumnarResult, ColumnMeta};
use spacestorage_query::columnar_ir::OutputFormat;
use spacestorage_query::relational::LiteralValue;
use spacestorage_query::CancelToken;
use spacestorage_storage::blocking::{offload, SeamLog};
use spacestorage_types::ValueDomain;
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::error::ColumnarError;
use crate::plain::decode_column;

/// The work-site name every offloaded encode records in the blocking seam log.
pub const FORMAT_ENCODE_SITE: &str = "format_encode";

/// Default row-format buffer (`§5.3`).
pub const DEFAULT_MAX_FORMAT_BUFFER_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatKind {
    Native,
    RowBinary,
    Csv,
    Tsv,
    JsonEachRow,
}

impl FormatKind {
    pub fn from_output(format: OutputFormat) -> Self {
        match format {
            OutputFormat::Native => Self::Native,
            OutputFormat::RowBinary => Self::RowBinary,
            OutputFormat::Csv => Self::Csv,
            OutputFormat::Tsv => Self::Tsv,
            OutputFormat::JsonEachRow => Self::JsonEachRow,
        }
    }

    /// Resolve a `FORMAT <name>` token. An unknown name is `48` before the first
    /// row is produced.
    pub fn from_name(name: &str) -> Result<Self, ColumnarError> {
        match name.to_ascii_lowercase().as_str() {
            "native" => Ok(Self::Native),
            "rowbinary" => Ok(Self::RowBinary),
            "csv" => Ok(Self::Csv),
            "tsv" | "tabseparated" => Ok(Self::Tsv),
            "jsoneachrow" => Ok(Self::JsonEachRow),
            other => Err(ColumnarError::not_implemented(
                "format",
                format!("format {other} is not implemented in W1"),
            )),
        }
    }

    pub fn content_type(self) -> &'static str {
        match self {
            Self::Native | Self::RowBinary => "application/octet-stream",
            Self::Csv => "text/csv; charset=UTF-8",
            Self::Tsv => "text/tab-separated-values; charset=UTF-8",
            Self::JsonEachRow => "application/x-ndjson; charset=UTF-8",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Native => "Native",
            Self::RowBinary => "RowBinary",
            Self::Csv => "CSV",
            Self::Tsv => "TSV",
            Self::JsonEachRow => "JSONEachRow",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct FormatConfig {
    pub max_format_buffer_bytes: usize,
}

impl Default for FormatConfig {
    fn default() -> Self {
        Self {
            max_format_buffer_bytes: DEFAULT_MAX_FORMAT_BUFFER_BYTES,
        }
    }
}

/// Encode a result into `sink`, returning the number of bytes written. The sink
/// is called with chunks no larger than the configured buffer, so backpressure
/// is the caller's write and a failing sink stops production immediately.
pub fn encode<F>(
    result: &ColumnarResult,
    kind: FormatKind,
    config: &FormatConfig,
    cancel: &CancelToken,
    sink: &mut F,
) -> Result<u64, ColumnarError>
where
    F: FnMut(&[u8]) -> Result<(), ColumnarError>,
{
    let mut buffered = BufferedSink::new(config.max_format_buffer_bytes.max(1), sink);
    // Encode one batch at a time through the same view the streaming path uses,
    // so a zero-row result with a schema emits its header block here too
    // (`T239`) and the in-memory bytes stay identical to the streamed ones.
    for index in 0..batch_count(result) {
        if cancel.is_cancelled() {
            return Err(ColumnarError::Cancelled);
        }
        let Some(batch) = batch_at(result, index) else {
            continue;
        };
        let one = ColumnarResult {
            schema: result.schema.clone(),
            batches: vec![batch],
            tag: String::new(),
            rows: 0,
            counters: Default::default(),
        };
        match kind {
            FormatKind::Native => native::encode(&one, cancel, &mut buffered)?,
            FormatKind::RowBinary => rowbinary::encode(&one, cancel, &mut buffered)?,
            FormatKind::Csv => csv::encode(&one, cancel, &mut buffered)?,
            FormatKind::Tsv => tsv::encode(&one, cancel, &mut buffered)?,
            FormatKind::JsonEachRow => jsoneachrow::encode(&one, cancel, &mut buffered)?,
        }
    }
    buffered.finish()?;
    Ok(buffered.written())
}

/// Encode into a `Vec` (tests and HTTP responses that are already bounded).
pub fn encode_to_vec(
    result: &ColumnarResult,
    kind: FormatKind,
    config: &FormatConfig,
    cancel: &CancelToken,
) -> Result<Vec<u8>, ColumnarError> {
    let mut out = Vec::new();
    encode(result, kind, config, cancel, &mut |chunk| {
        out.extend_from_slice(chunk);
        Ok(())
    })?;
    Ok(out)
}

/// Encode `result` with the CPU-heavy work on the blocking pool (`T111`/`T117`).
///
/// Each batch (one granule) is encoded as its own bounded chunk list: an
/// [`offload`] closure produces chunks no larger than
/// [`FormatConfig::max_format_buffer_bytes`], and the async caller writes them
/// to `sink` in order. A cancelled token or a failing sink stops production
/// immediately, so no partial row is followed by a silent success. The seam log
/// records [`FORMAT_ENCODE_SITE`] once per batch, always as `OffWorker`.
pub async fn encode_offloaded<F>(
    result: &ColumnarResult,
    kind: FormatKind,
    config: &FormatConfig,
    cancel: &CancelToken,
    log: &SeamLog,
    sink: &mut F,
) -> Result<u64, ColumnarError>
where
    F: FnMut(&[u8]) -> Result<(), ColumnarError>,
{
    let mut written = 0u64;
    for index in 0..batch_count(result) {
        if cancel.is_cancelled() {
            return Err(ColumnarError::Cancelled);
        }
        let Some(batch) = batch_at(result, index) else {
            continue;
        };
        let chunks =
            encode_batch_offloaded(&result.schema, batch, kind, *config, cancel.clone(), log)
                .await?;
        for chunk in chunks {
            if cancel.is_cancelled() {
                return Err(ColumnarError::Cancelled);
            }
            sink(&chunk)?;
            written += chunk.len() as u64;
        }
    }
    Ok(written)
}

/// Stream `result` to an async writer through the same offloaded per-batch
/// encode (`T230`).
///
/// Each batch (one granule) is encoded on the blocking pool, then written in
/// bounded chunks. `packet_id` is `Some(1)` for the native transport (one
/// `Data` packet per block) and `None` for HTTP (a bare block stream). A
/// cancelled token or a failing writer (client disconnect) stops production
/// immediately; a partial row is never followed by a silent success.
pub async fn encode_offloaded_stream<W>(
    result: &ColumnarResult,
    kind: FormatKind,
    config: &FormatConfig,
    cancel: &CancelToken,
    log: &SeamLog,
    writer: &mut W,
    packet_id: Option<u8>,
) -> Result<u64, ColumnarError>
where
    W: AsyncWrite + Unpin,
{
    encode_offloaded_stream_from(
        result, 0, kind, config, cancel, log, writer, packet_id,
    )
    .await
}

/// Encode the first batch (or the synthesized zero-row granule) on the blocking
/// pool without touching a writer (`T238`/`T242`).
///
/// The HTTP handler calls this before it commits the `200 OK` head, so an
/// encoder failure on the first block can still be answered `500` with the
/// exception code. The returned chunks are exactly what
/// [`encode_offloaded_stream_from`] would write for batch `0`.
pub async fn encode_first_batch_offloaded(
    result: &ColumnarResult,
    kind: FormatKind,
    config: &FormatConfig,
    cancel: &CancelToken,
    log: &SeamLog,
) -> Result<Vec<Vec<u8>>, ColumnarError> {
    let Some(batch) = batch_at(result, 0) else {
        return Ok(Vec::new());
    };
    encode_batch_offloaded(
        &result.schema,
        batch,
        kind,
        *config,
        cancel.clone(),
        log,
    )
    .await
}

/// Stream `result` from `start` (0-based batch index) onward. Each batch is
/// cloned one at a time, never the whole batch vector (`T237`).
pub async fn encode_offloaded_stream_from<W>(
    result: &ColumnarResult,
    start: usize,
    kind: FormatKind,
    config: &FormatConfig,
    cancel: &CancelToken,
    log: &SeamLog,
    writer: &mut W,
    packet_id: Option<u8>,
) -> Result<u64, ColumnarError>
where
    W: AsyncWrite + Unpin,
{
    let mut written = 0u64;
    for index in start..batch_count(result) {
        if cancel.is_cancelled() {
            return Err(ColumnarError::Cancelled);
        }
        let Some(batch) = batch_at(result, index) else {
            continue;
        };
        let chunks =
            encode_batch_offloaded(&result.schema, batch, kind, *config, cancel.clone(), log)
                .await?;
        let mut first = true;
        for chunk in chunks {
            if cancel.is_cancelled() {
                return Err(ColumnarError::Cancelled);
            }
            if first {
                if let Some(packet) = packet_id {
                    writer
                        .write_all(&[packet])
                        .await
                        .map_err(|error| ColumnarError::Io(error.to_string()))?;
                    written += 1;
                }
                first = false;
            }
            writer
                .write_all(&chunk)
                .await
                .map_err(|error| ColumnarError::Io(error.to_string()))?;
            written += chunk.len() as u64;
        }
    }
    writer
        .flush()
        .await
        .map_err(|error| ColumnarError::Io(error.to_string()))?;
    Ok(written)
}

/// How many batches the stream carries. A zero-row result with a schema gets
/// one synthesized granule so it still carries its header; a result with no
/// schema and no batches produces nothing.
fn batch_count(result: &ColumnarResult) -> usize {
    if result.batches.is_empty() && !result.schema.is_empty() {
        1
    } else {
        result.batches.len()
    }
}

/// The `index`-th batch, cloning exactly one granule, or the synthesized
/// zero-row batch that carries `result.schema` (`T239`).
fn batch_at(
    result: &ColumnarResult,
    index: usize,
) -> Option<spacestorage_query::capability::ColumnBatch> {
    if let Some(batch) = result.batches.get(index) {
        return Some(batch.clone());
    }
    if index == result.batches.len() && !result.schema.is_empty() {
        let columns = result
            .schema
            .iter()
            .enumerate()
            .map(|(position, meta)| {
                spacestorage_query::capability::EncodedColumn {
                    ordinal: position as u16,
                    domain: meta.domain,
                    plain: Vec::new(),
                    nulls: None,
                }
            })
            .collect();
        return Some(spacestorage_query::capability::ColumnBatch { rows: 0, columns });
    }
    None
}

/// Encode exactly one batch on the blocking pool; every returned chunk is no
/// larger than `config.max_format_buffer_bytes`.
async fn encode_batch_offloaded(
    schema: &[ColumnMeta],
    batch: spacestorage_query::capability::ColumnBatch,
    kind: FormatKind,
    config: FormatConfig,
    cancel: CancelToken,
    log: &SeamLog,
) -> Result<Vec<Vec<u8>>, ColumnarError> {
    let one = ColumnarResult {
        schema: schema.to_vec(),
        batches: vec![batch],
        tag: String::new(),
        rows: 0,
        counters: Default::default(),
    };
    offload(log, FORMAT_ENCODE_SITE, move || {
        let mut chunks: Vec<Vec<u8>> = Vec::new();
        let outcome = encode(&one, kind, &config, &cancel, &mut |chunk| {
            chunks.push(chunk.to_vec());
            Ok(())
        });
        outcome.map(|_| chunks)
    })
    .await
    .map_err(ColumnarError::from)?
}

/// A bounded staging buffer in front of the caller's sink.
pub struct BufferedSink<'a, F> {
    buffer: Vec<u8>,
    max: usize,
    sink: &'a mut F,
    written: u64,
}

impl<'a, F> BufferedSink<'a, F>
where
    F: FnMut(&[u8]) -> Result<(), ColumnarError>,
{
    pub fn new(max: usize, sink: &'a mut F) -> Self {
        Self {
            buffer: Vec::with_capacity(max.min(64 * 1024)),
            max,
            sink,
            written: 0,
        }
    }

    pub fn written(&self) -> u64 {
        self.written
    }

    /// Append bytes, flushing whenever the buffer would exceed its limit. A
    /// value larger than the limit is emitted in bounded pieces.
    pub fn push(&mut self, bytes: &[u8]) -> Result<(), ColumnarError> {
        let mut rest = bytes;
        while !rest.is_empty() {
            let room = self.max.saturating_sub(self.buffer.len());
            if room == 0 {
                self.flush()?;
                continue;
            }
            let take = room.min(rest.len());
            self.buffer.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            if self.buffer.len() >= self.max {
                self.flush()?;
            }
        }
        Ok(())
    }

    pub fn push_byte(&mut self, byte: u8) -> Result<(), ColumnarError> {
        self.push(&[byte])
    }

    pub fn flush(&mut self) -> Result<(), ColumnarError> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let chunk = std::mem::take(&mut self.buffer);
        self.buffer = Vec::with_capacity(self.max.min(64 * 1024));
        (self.sink)(&chunk)?;
        self.written += chunk.len() as u64;
        Ok(())
    }

    pub fn finish(&mut self) -> Result<(), ColumnarError> {
        self.flush()
    }
}

/// Decode one encoded column from a batch.
pub fn decode_batch_column(
    column: &spacestorage_query::capability::EncodedColumn,
    rows: usize,
) -> Result<Vec<LiteralValue>, ColumnarError> {
    decode_column(column.domain, &column.plain, rows)
}

/// The ClickHouse-spelled type of one result column.
pub fn type_name(meta: &ColumnMeta) -> String {
    crate::plain::clickhouse_type_name(meta.domain)
}

/// `YYYY-MM-DD` from days since 1970-01-01.
pub fn date_text(days: i32) -> String {
    let (year, month, day) = spacestorage_query::columnar_ir::civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}")
}

/// `YYYY-MM-DD hh:mm:ss` (UTC) from seconds since the epoch.
pub fn datetime_text(seconds: i64) -> String {
    let days = seconds.div_euclid(86_400);
    let rest = seconds.rem_euclid(86_400);
    let (year, month, day) = spacestorage_query::columnar_ir::civil_from_days(
        i32::try_from(days).unwrap_or(i32::MAX),
    );
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}",
        rest / 3600,
        (rest % 3600) / 60,
        rest % 60
    )
}

/// Canonical text for a scalar (used by CSV/TSV and JSON strings).
pub fn value_text(domain: ValueDomain, value: &LiteralValue) -> Result<String, ColumnarError> {
    Ok(match (domain, value) {
        (_, LiteralValue::UInt(v)) => v.to_string(),
        (_, LiteralValue::Int(v)) => v.to_string(),
        (_, LiteralValue::Float(v)) => {
            if v.is_finite() {
                // Rust's Display is the shortest representation that round-trips.
                format!("{v}")
            } else {
                return Err(ColumnarError::Format {
                    what: "nan_inf".into(),
                    detail: format!("{v} has no text form"),
                });
            }
        }
        (_, LiteralValue::String(v)) => v.clone(),
        (_, LiteralValue::FixedString(bytes)) => String::from_utf8(bytes.clone()).map_err(|_| {
            ColumnarError::Format {
                what: "fixedstring_utf8".into(),
                detail: "FixedString is not valid UTF-8".into(),
            }
        })?,
        (_, LiteralValue::Date(days)) => date_text(*days),
        (_, LiteralValue::DateTime(seconds)) => datetime_text(*seconds),
    })
}

/// The ClickHouse value encoding shared by Native and RowBinary (`§4`).
pub fn encode_wire_value(
    domain: ValueDomain,
    value: &LiteralValue,
    out: &mut Vec<u8>,
) -> Result<(), ColumnarError> {
    match (domain, value) {
        (ValueDomain::Uint8, LiteralValue::UInt(v)) => {
            out.push(u8::try_from(*v).map_err(|_| out_of_range("UInt8", *v))?)
        }
        (ValueDomain::Uint16, LiteralValue::UInt(v)) => {
            out.extend_from_slice(&u16::try_from(*v).map_err(|_| out_of_range("UInt16", *v))?.to_le_bytes())
        }
        (ValueDomain::Uint32, LiteralValue::UInt(v)) => {
            out.extend_from_slice(&u32::try_from(*v).map_err(|_| out_of_range("UInt32", *v))?.to_le_bytes())
        }
        (ValueDomain::Uint64, LiteralValue::UInt(v)) => out.extend_from_slice(&v.to_le_bytes()),
        (ValueDomain::Int8, LiteralValue::Int(v)) => {
            out.push(i8::try_from(*v).map_err(|_| out_of_range("Int8", *v as u64))? as u8)
        }
        (ValueDomain::Int16, LiteralValue::Int(v)) => {
            out.extend_from_slice(&i16::try_from(*v).map_err(|_| out_of_range("Int16", *v as u64))?.to_le_bytes())
        }
        (ValueDomain::Int32, LiteralValue::Int(v)) => {
            out.extend_from_slice(&i32::try_from(*v).map_err(|_| out_of_range("Int32", *v as u64))?.to_le_bytes())
        }
        (ValueDomain::Int64, LiteralValue::Int(v)) => out.extend_from_slice(&v.to_le_bytes()),
        (ValueDomain::Float64, LiteralValue::Float(v)) => out.extend_from_slice(&v.to_le_bytes()),
        (ValueDomain::Utf8, LiteralValue::String(v)) => {
            put_varint(out, v.len() as u64);
            out.extend_from_slice(v.as_bytes());
        }
        (ValueDomain::FixedString { len }, LiteralValue::FixedString(bytes)) => {
            let width = len as usize;
            if bytes.len() != width {
                return Err(ColumnarError::bad_argument(
                    "fixedstring_width",
                    format!("FixedString({width}) value has {} bytes", bytes.len()),
                ));
            }
            out.extend_from_slice(bytes);
        }
        (ValueDomain::Date, LiteralValue::Date(days)) => {
            let raw = u16::try_from(*days).map_err(|_| out_of_range("Date", 0))?;
            out.extend_from_slice(&raw.to_le_bytes());
        }
        (ValueDomain::DateTime, LiteralValue::DateTime(seconds)) => {
            let raw = u32::try_from(*seconds).map_err(|_| out_of_range("DateTime", 0))?;
            out.extend_from_slice(&raw.to_le_bytes());
        }
        (domain, value) => {
            return Err(ColumnarError::type_mismatch(
                "format_value",
                format!("{} cannot encode {value:?}", domain.report_name()),
            ))
        }
    }
    Ok(())
}

fn out_of_range(name: &str, value: u64) -> ColumnarError {
    ColumnarError::bad_argument("value_range", format!("{value} does not fit {name}"))
}

pub fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

pub fn put_wire_string(out: &mut Vec<u8>, value: &str) {
    put_varint(out, value.len() as u64);
    out.extend_from_slice(value.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_query::capability::{ColumnBatch, EncodedColumn};
    use spacestorage_types::ValueDomain;

    fn result(rows: u32, column_count: u16) -> ColumnarResult {
        let mut columns = Vec::new();
        for ordinal in 0..column_count {
            let values: Vec<LiteralValue> = (0..rows)
                .map(|row| LiteralValue::UInt(row as u64 + ordinal as u64))
                .collect();
            columns.push(EncodedColumn {
                ordinal,
                domain: ValueDomain::Uint64,
                plain: crate::plain::encode_column(ValueDomain::Uint64, &values).unwrap(),
                nulls: None,
            });
        }
        ColumnarResult {
            schema: (0..column_count)
                .map(|ordinal| ColumnMeta {
                    name: format!("c{ordinal}"),
                    domain: ValueDomain::Uint64,
                    nullable: false,
                })
                .collect(),
            batches: vec![ColumnBatch { rows, columns }],
            tag: "select".into(),
            rows: rows as u64,
            counters: Default::default(),
        }
    }

    /// T118: the staging buffer never exceeds its limit, and the full byte
    /// stream is still produced.
    #[test]
    fn format_buffer_is_bounded_and_flushes_at_the_limit() {
        let result = result(100, 3);
        let config = FormatConfig {
            max_format_buffer_bytes: 64,
        };
        let cancel = CancelToken::new();
        let mut chunks = Vec::new();
        let mut max_chunk = 0usize;
        let total = encode(&result, FormatKind::Tsv, &config, &cancel, &mut |chunk| {
            max_chunk = max_chunk.max(chunk.len());
            chunks.push(chunk.to_vec());
            Ok(())
        })
        .unwrap();
        assert!(!chunks.is_empty());
        assert!(max_chunk <= 64, "chunk={max_chunk}");
        assert_eq!(total, chunks.iter().map(Vec::len).sum::<usize>() as u64);
    }

    /// T118: cancellation stops production; a failing sink (client disconnect)
    /// stops immediately and is reported.
    #[test]
    fn cancel_and_client_disconnect_stop_format_production_promptly() {
        let result = result(1000, 3);
        let config = FormatConfig::default();
        let cancel = CancelToken::new();
        let mut calls = 0usize;
        let error = encode(&result, FormatKind::Csv, &config, &cancel, &mut |_chunk| {
            calls += 1;
            Err(ColumnarError::Cancelled)
        })
        .unwrap_err();
        assert!(matches!(error, ColumnarError::Cancelled));
        assert_eq!(calls, 1, "the first refused write stops the encoder");

        // A pre-cancelled token produces no row at all.
        let cancel = CancelToken::new();
        cancel.cancel();
        let error = encode_to_vec(&result, FormatKind::Tsv, &config, &cancel).unwrap_err();
        assert!(matches!(error, ColumnarError::Cancelled));
    }

    /// T109: an unknown format is refused before any byte is produced.
    #[test]
    fn unknown_format_refuses_48_before_the_first_byte() {
        let error = FormatKind::from_name("ORC").unwrap_err();
        assert_eq!(error.code(), 48);
        assert!(format!("{error}").contains("orc"));
    }

    /// T117: the three streaming row encoders run on the blocking pool, and
    /// every emitted chunk stays within `max_format_buffer_bytes`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn streaming_row_encoders_offload_and_bound_their_buffer() {
        let result = result(500, 4);
        let config = FormatConfig {
            max_format_buffer_bytes: 48,
        };
        for kind in [FormatKind::Csv, FormatKind::Tsv, FormatKind::JsonEachRow] {
            let log = SeamLog::new();
            let cancel = CancelToken::new();
            let mut chunks: Vec<Vec<u8>> = Vec::new();
            let written = encode_offloaded(&result, kind, &config, &cancel, &log, &mut |chunk| {
                chunks.push(chunk.to_vec());
                Ok(())
            })
            .await
            .unwrap();
            let sites = log.site(FORMAT_ENCODE_SITE);
            assert_eq!(sites.len(), result.batches.len(), "{kind:?}");
            assert!(log.all_off_worker(), "{kind:?} ran on an async worker");
            assert!(
                chunks.iter().all(|chunk| chunk.len() <= config.max_format_buffer_bytes),
                "{kind:?} emitted an oversized chunk"
            );
            assert_eq!(written, chunks.iter().map(Vec::len).sum::<usize>() as u64);
        }
    }

    /// T230: the async wire stream writes bounded chunks produced off-worker,
    /// and the bytes are exactly the in-memory encoding.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stream_writes_bounded_chunks_off_worker() {
        let result = result(500, 3);
        let config = FormatConfig {
            max_format_buffer_bytes: 64,
        };
        let log = SeamLog::new();
        let cancel = CancelToken::new();
        let mut writer = RecordingWriter::default();
        let written = encode_offloaded_stream(
            &result,
            FormatKind::Tsv,
            &config,
            &cancel,
            &log,
            &mut writer,
            None,
        )
        .await
        .unwrap();

        assert!(log.all_off_worker(), "stream encode ran on an async worker");
        assert_eq!(log.site(FORMAT_ENCODE_SITE).len(), result.batches.len());
        assert_eq!(written, writer.bytes.len() as u64);
        assert!(
            writer.writes.iter().all(|len| *len <= config.max_format_buffer_bytes),
            "an oversized write reached the socket: {:?}",
            writer.writes
        );
        let direct =
            encode_to_vec(&result, FormatKind::Tsv, &config, &cancel).unwrap();
        assert_eq!(writer.bytes, direct);
    }

    /// T230: the native stream prefixes one Data packet id per block; the HTTP
    /// body is the bare block stream with no packet framing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn native_stream_prefixes_one_data_packet_per_block() {
        let result = result(4, 1);
        let config = FormatConfig::default();
        let log = SeamLog::new();
        let cancel = CancelToken::new();
        let mut framed = RecordingWriter::default();
        encode_offloaded_stream(
            &result,
            FormatKind::Native,
            &config,
            &cancel,
            &log,
            &mut framed,
            Some(1),
        )
        .await
        .unwrap();
        let mut bare = RecordingWriter::default();
        encode_offloaded_stream(
            &result,
            FormatKind::Native,
            &config,
            &cancel,
            &log,
            &mut bare,
            None,
        )
        .await
        .unwrap();

        assert_eq!(framed.bytes.first(), Some(&1), "Data packet id");
        assert_eq!(&framed.bytes[1..], bare.bytes.as_slice());
    }

    /// T230: a cancelled token and a dropped client both stop production; no
    /// later batch is encoded after the first failed write.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stream_cancel_and_disconnect_stop_production() {
        let config = FormatConfig::default();
        // A pre-cancelled token produces no batch and no write.
        let pre_cancelled = result(10, 2);
        let log = SeamLog::new();
        let cancel = CancelToken::new();
        cancel.cancel();
        let mut writer = RecordingWriter::default();
        let error = encode_offloaded_stream(
            &pre_cancelled,
            FormatKind::Csv,
            &config,
            &cancel,
            &log,
            &mut writer,
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(error, ColumnarError::Cancelled));
        assert!(writer.bytes.is_empty());
        assert!(log.is_empty());

        // Two batches, a writer that refuses the first write: the second batch
        // must never be encoded.
        let mut result = result(2, 1);
        result.batches.push(result.batches[0].clone());
        result.rows *= 2;
        let log = SeamLog::new();
        let cancel = CancelToken::new();
        let mut writer = RecordingWriter {
            fail_after: Some(0),
            ..RecordingWriter::default()
        };
        let error = encode_offloaded_stream(
            &result,
            FormatKind::Tsv,
            &config,
            &cancel,
            &log,
            &mut writer,
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(error, ColumnarError::Io(_)), "{error:?}");
        assert_eq!(
            log.site(FORMAT_ENCODE_SITE).len(),
            1,
            "encoding continued after the client dropped"
        );
    }

    /// An `AsyncWrite` that records each write size and can refuse after N.
    #[derive(Default)]
    struct RecordingWriter {
        bytes: Vec<u8>,
        writes: Vec<usize>,
        fail_after: Option<usize>,
    }

    impl tokio::io::AsyncWrite for RecordingWriter {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            if let Some(limit) = self.fail_after {
                if self.writes.len() >= limit {
                    return std::task::Poll::Ready(Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "client disconnected",
                    )));
                }
            }
            self.writes.push(buf.len());
            self.bytes.extend_from_slice(buf);
            std::task::Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }
}
