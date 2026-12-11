//! Output formats (`025` Phase 17): Native, RowBinary, CSV, TSV, JSONEachRow.
//!
//! Format bytes are produced here, never in a handler: the handler chooses a
//! format and writes what this module returns. Row formats stream with a bounded
//! buffer (`max_format_buffer_bytes`, default 1 MiB), honour cancellation at
//! every row and stop at the first sink error (client disconnect), so a partial
//! row is never followed by a silent success.

pub mod csv;
pub mod jsoneachrow;
pub mod msgpack;
pub mod native;
pub mod rowbinary;
pub mod tsv;
pub mod xml;

use spacestorage_query::capability::{ColumnarResult, ColumnMeta};
use spacestorage_query::columnar_ir::OutputFormat;
use spacestorage_query::relational::LiteralValue;
use spacestorage_query::CancelToken;
use spacestorage_storage::blocking::{offload, SeamLog};
use spacestorage_types::ValueDomain;
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::error::ColumnarError;
use crate::plain::decode_column_data;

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
    Xml,
    MsgPack,
    Parquet,
    Orc,
    Arrow,
    Avro,
    Protobuf,
}

impl FormatKind {
    /// The one variant table shared with the front end. A recognized but
    /// unimplemented format maps to its variant here and is refused by
    /// [`Self::check_supported`] before any row is produced.
    pub fn from_output(format: OutputFormat) -> Self {
        match format {
            OutputFormat::Native => Self::Native,
            OutputFormat::RowBinary => Self::RowBinary,
            OutputFormat::Csv => Self::Csv,
            OutputFormat::Tsv => Self::Tsv,
            OutputFormat::JsonEachRow => Self::JsonEachRow,
            OutputFormat::Xml => Self::Xml,
            OutputFormat::MsgPack => Self::MsgPack,
            OutputFormat::Parquet => Self::Parquet,
            OutputFormat::Orc => Self::Orc,
            OutputFormat::Arrow => Self::Arrow,
            OutputFormat::Avro => Self::Avro,
            OutputFormat::Protobuf => Self::Protobuf,
        }
    }

    /// Resolve a `FORMAT <name>` token. An unknown name and a recognized but
    /// unimplemented format are both `48` before the first row is produced.
    pub fn from_name(name: &str) -> Result<Self, ColumnarError> {
        let kind = match name.to_ascii_lowercase().as_str() {
            "native" => Self::Native,
            "rowbinary" => Self::RowBinary,
            "csv" => Self::Csv,
            "tsv" | "tabseparated" => Self::Tsv,
            "jsoneachrow" => Self::JsonEachRow,
            "xml" => Self::Xml,
            "msgpack" | "messagepack" => Self::MsgPack,
            "parquet" => Self::Parquet,
            "orc" => Self::Orc,
            "arrow" => Self::Arrow,
            "avro" => Self::Avro,
            "protobuf" => Self::Protobuf,
            other => {
                return Err(ColumnarError::not_implemented(
                    "format",
                    format!("format {other} is not implemented in W1"),
                ))
            }
        };
        kind.check_supported()?;
        Ok(kind)
    }

    /// A named `48` for a format this build recognizes but does not write.
    pub fn check_supported(self) -> Result<(), ColumnarError> {
        let name = match self {
            Self::Parquet => "Parquet",
            Self::Orc => "ORC",
            Self::Arrow => "Arrow",
            Self::Avro => "Avro",
            Self::Protobuf => "Protobuf",
            _ => return Ok(()),
        };
        Err(ColumnarError::not_implemented(
            "format",
            format!(
                "format {name} is not implemented: its binary schema/framing needs a writer dependency this build does not carry"
            ),
        ))
    }

    pub fn content_type(self) -> &'static str {
        match self {
            Self::Native | Self::RowBinary => "application/octet-stream",
            Self::Csv => "text/csv; charset=UTF-8",
            Self::Tsv => "text/tab-separated-values; charset=UTF-8",
            Self::JsonEachRow => "application/x-ndjson; charset=UTF-8",
            Self::Xml => "application/xml; charset=UTF-8",
            Self::MsgPack => "application/msgpack",
            Self::Parquet
            | Self::Orc
            | Self::Arrow
            | Self::Avro
            | Self::Protobuf => "application/octet-stream",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Native => "Native",
            Self::RowBinary => "RowBinary",
            Self::Csv => "CSV",
            Self::Tsv => "TSV",
            Self::JsonEachRow => "JSONEachRow",
            Self::Xml => "XML",
            Self::MsgPack => "MsgPack",
            Self::Parquet => "Parquet",
            Self::Orc => "ORC",
            Self::Arrow => "Arrow",
            Self::Avro => "Avro",
            Self::Protobuf => "Protobuf",
        }
    }
}

/// The XML document root (`FORMAT XML`).
const XML_ROOT_OPEN: &[u8] = b"<result>\n";
const XML_ROOT_CLOSE: &[u8] = b"</result>\n";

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
///
/// `FORMAT XML` wraps the whole result in one `<result>` element; the per-batch
/// helper used by the streaming paths emits the root once, never per granule.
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
    encode_impl(result, kind, config, cancel, true, sink)
}

fn encode_impl<F>(
    result: &ColumnarResult,
    kind: FormatKind,
    config: &FormatConfig,
    cancel: &CancelToken,
    emit_root: bool,
    sink: &mut F,
) -> Result<u64, ColumnarError>
where
    F: FnMut(&[u8]) -> Result<(), ColumnarError>,
{
    kind.check_supported()?;
    let mut buffered = BufferedSink::new(config.max_format_buffer_bytes.max(1), sink);
    let root = emit_root && kind == FormatKind::Xml;
    if root {
        buffered.push(XML_ROOT_OPEN)?;
    }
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
        encode_one_batch(&one, kind, cancel, &mut buffered)?;
    }
    if root {
        buffered.push(XML_ROOT_CLOSE)?;
    }
    buffered.finish()?;
    Ok(buffered.written())
}

/// Encode exactly the batches present in `one` (a single granule) with no
/// document framing. The caller owns XML's `<result>` wrapper.
fn encode_one_batch<F>(
    one: &ColumnarResult,
    kind: FormatKind,
    cancel: &CancelToken,
    buffered: &mut BufferedSink<'_, F>,
) -> Result<(), ColumnarError>
where
    F: FnMut(&[u8]) -> Result<(), ColumnarError>,
{
    match kind {
        FormatKind::Native => native::encode(one, cancel, buffered),
        FormatKind::RowBinary => rowbinary::encode(one, cancel, buffered),
        FormatKind::Csv => csv::encode(one, cancel, buffered),
        FormatKind::Tsv => tsv::encode(one, cancel, buffered),
        FormatKind::JsonEachRow => jsoneachrow::encode(one, cancel, buffered),
        FormatKind::Xml => {
            let rows = decode_batch_rows(one)?;
            xml::encode_rows(&one.schema, &rows, buffered)
        }
        FormatKind::MsgPack => {
            let rows = decode_batch_rows(one)?;
            msgpack::encode_rows(&one.schema, &rows, buffered)
        }
        FormatKind::Parquet
        | FormatKind::Orc
        | FormatKind::Arrow
        | FormatKind::Avro
        | FormatKind::Protobuf => kind.check_supported(),
    }
}

/// Decode every column of a one-batch result into row-major values for the
/// formats that need whole rows (XML, MsgPack).
fn decode_batch_rows(result: &ColumnarResult) -> Result<Vec<Vec<LiteralValue>>, ColumnarError> {
    let Some(batch) = result.batches.first() else {
        return Ok(Vec::new());
    };
    let rows = batch.rows as usize;
    let mut columns = Vec::with_capacity(batch.columns.len());
    for column in &batch.columns {
        columns.push(decode_batch_column(column, rows)?);
    }
    let mut out = Vec::with_capacity(rows);
    for row in 0..rows {
        let mut values = Vec::with_capacity(columns.len());
        for column in &columns {
            values.push(column[row].clone());
        }
        out.push(values);
    }
    Ok(out)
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
    let root = kind == FormatKind::Xml && batch_count(result) > 0;
    if root {
        sink(XML_ROOT_OPEN)?;
        written += XML_ROOT_OPEN.len() as u64;
    }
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
    if root {
        sink(XML_ROOT_CLOSE)?;
        written += XML_ROOT_CLOSE.len() as u64;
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
    let mut chunks = Vec::new();
    if kind == FormatKind::Xml {
        chunks.push(XML_ROOT_OPEN.to_vec());
    }
    chunks.extend(
        encode_batch_offloaded(
            &result.schema,
            batch,
            kind,
            *config,
            cancel.clone(),
            log,
        )
        .await?,
    );
    Ok(chunks)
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
    let root = kind == FormatKind::Xml && batch_count(result) > 0;
    if root && start == 0 {
        writer
            .write_all(XML_ROOT_OPEN)
            .await
            .map_err(|error| ColumnarError::Io(error.to_string()))?;
        written += XML_ROOT_OPEN.len() as u64;
    }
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
    if root {
        writer
            .write_all(XML_ROOT_CLOSE)
            .await
            .map_err(|error| ColumnarError::Io(error.to_string()))?;
        written += XML_ROOT_CLOSE.len() as u64;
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
                    domain: meta.domain.clone(),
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
        let outcome = encode_impl(&one, kind, &config, &cancel, false, &mut |chunk| {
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
    decode_column_data(
        &column.domain,
        &column.plain,
        column.nulls.as_deref(),
        rows,
    )
}

/// The ClickHouse-spelled type of one result column.
pub fn type_name(meta: &ColumnMeta) -> String {
    crate::plain::clickhouse_type_name(meta.domain.clone())
}
/// One `INSERT … FORMAT` decode failure, carrying the block/row/column the
/// caller must name (`FR-CH-193`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InsertFormatFailure {
    pub block: usize,
    pub row: usize,
    pub column: String,
    pub message: String,
}

impl InsertFormatFailure {
    /// `27 CANNOT_PARSE_INPUT_ASSERTION_FAILED`, the documented input error.
    pub fn code(&self) -> u16 {
        27
    }

    pub fn text(&self) -> String {
        let column = if self.column.is_empty() {
            String::new()
        } else {
            format!(", column {}", self.column)
        };
        format!(
            "cannot parse input: block {}, row {}{column}: {}",
            self.block, self.row, self.message
        )
    }
}

/// The decoded blocks of an `INSERT … FORMAT` payload plus, when a later block
/// failed, the named failure. Earlier complete blocks stay decodable so their
/// rows can be made durable before the error is reported.
#[derive(Debug, Default, PartialEq)]
pub struct DecodedInsert {
    pub blocks: Vec<Vec<Vec<LiteralValue>>>,
    pub failure: Option<InsertFormatFailure>,
}

/// Decode an `INSERT … FORMAT <name>` payload into blocks of at most
/// `block_rows` rows. Only the formats this build reads are accepted; every
/// other recognized format is refused by name before the payload is touched.
pub fn decode_insert(
    kind: FormatKind,
    payload: &[u8],
    columns: &[ColumnMeta],
    block_rows: usize,
) -> Result<DecodedInsert, ColumnarError> {
    kind.check_supported()?;
    match kind {
        FormatKind::Xml => Ok(xml::decode(payload, columns, block_rows)),
        FormatKind::MsgPack => Ok(msgpack::decode(payload, columns, block_rows)),
        other => Err(ColumnarError::not_implemented(
            "format",
            format!(
                "FORMAT {} is not an input format this build decodes; use XML or MsgPack",
                other.as_str()
            ),
        )),
    }
}

/// Parse one canonical text value (`CSV`/`TSV`/`XML` grammar) into the typed
/// value of `domain`. A value that does not fit is a named bad argument, never
/// a silent default (`FR-CH-193`).
pub fn parse_text_value(domain: ValueDomain, text: &str) -> Result<LiteralValue, ColumnarError> {
    let trimmed = text.trim();
    Ok(match domain {
        ValueDomain::Nullable { inner } => {
            if trimmed == "\\N" || trimmed.eq_ignore_ascii_case("NULL") || trimmed.is_empty() {
                LiteralValue::Null
            } else {
                parse_text_value(*inner, trimmed)?
            }
        }
        ValueDomain::LowCardinality { inner, .. } => parse_text_value(*inner, trimmed)?,
        ValueDomain::Uint8 => LiteralValue::UInt(parse_unsigned(trimmed, u64::from(u8::MAX), "UInt8")?),
        ValueDomain::Uint16 => {
            LiteralValue::UInt(parse_unsigned(trimmed, u64::from(u16::MAX), "UInt16")?)
        }
        ValueDomain::Uint32 => {
            LiteralValue::UInt(parse_unsigned(trimmed, u64::from(u32::MAX), "UInt32")?)
        }
        ValueDomain::Uint64 => LiteralValue::UInt(parse_u64(trimmed, "UInt64")?),
        ValueDomain::Int8 => LiteralValue::Int(parse_signed(trimmed, i16::from(i8::MIN), i16::from(i8::MAX), "Int8")? as i64),
        ValueDomain::Int16 => {
            LiteralValue::Int(parse_signed_i64(trimmed, i64::from(i16::MIN), i64::from(i16::MAX), "Int16")?)
        }
        ValueDomain::Int32 => {
            LiteralValue::Int(parse_signed_i64(trimmed, i64::from(i32::MIN), i64::from(i32::MAX), "Int32")?)
        }
        ValueDomain::Int64 => LiteralValue::Int(parse_i64(trimmed, "Int64")?),
        ValueDomain::Float64 => LiteralValue::Float(parse_f64(trimmed)?),
        ValueDomain::Float32 => LiteralValue::Float32(parse_f64(trimmed)? as f32),
        ValueDomain::Utf8 => LiteralValue::String(text.to_string()),
        ValueDomain::FixedString { len } => {
            let bytes = text.as_bytes();
            if bytes.len() > len as usize {
                return Err(bad_value(
                    "FixedString",
                    format!("{len}-byte value got {} bytes", bytes.len()),
                ));
            }
            let mut fixed = bytes.to_vec();
            fixed.resize(len as usize, 0);
            LiteralValue::FixedString(fixed)
        }
        ValueDomain::Date => LiteralValue::Date(parse_date_days(trimmed)?),
        ValueDomain::Date32 => LiteralValue::Date32(parse_date_days(trimmed)?),
        ValueDomain::DateTime => LiteralValue::DateTime(parse_datetime_seconds(trimmed)?),
        ValueDomain::DateTime64 { precision, .. } => LiteralValue::DateTime64 {
            ticks: parse_datetime64_ticks(trimmed, precision)?,
            precision,
        },
        ValueDomain::Uint128 => LiteralValue::UInt128(
            trimmed
                .parse::<u128>()
                .map_err(|_| bad_value("UInt128", format!("{trimmed:?} is not a UInt128")))?,
        ),
        ValueDomain::Int128 => LiteralValue::Int128(
            trimmed
                .parse::<i128>()
                .map_err(|_| bad_value("Int128", format!("{trimmed:?} is not an Int128")))?,
        ),
        ValueDomain::Uint256 => LiteralValue::UInt256(
            spacestorage_types::Uint256::from_decimal_str(trimmed).ok_or_else(|| {
                bad_value("UInt256", format!("{trimmed:?} is not a UInt256"))
            })?,
        ),
        ValueDomain::Int256 => LiteralValue::Int256(
            spacestorage_types::Int256::from_decimal_str(trimmed).ok_or_else(|| {
                bad_value("Int256", format!("{trimmed:?} is not an Int256"))
            })?,
        ),
        ValueDomain::Bool => LiteralValue::Bool(match trimmed.to_ascii_lowercase().as_str() {
            "true" | "1" => true,
            "false" | "0" => false,
            _ => return Err(bad_value("Bool", format!("{trimmed:?} is not a Bool"))),
        }),
        ValueDomain::Uuid => {
            let uuid = uuid::Uuid::parse_str(trimmed)
                .map_err(|_| bad_value("UUID", format!("{trimmed:?} is not a UUID")))?;
            LiteralValue::Uuid(*uuid.as_bytes())
        }
        ValueDomain::Ipv4 => LiteralValue::Ipv4(
            trimmed
                .parse::<std::net::Ipv4Addr>()
                .map_err(|_| bad_value("IPv4", format!("{trimmed:?} is not an IPv4 address")))?
                .into(),
        ),
        ValueDomain::Ipv6 => LiteralValue::Ipv6(
            trimmed
                .parse::<std::net::Ipv6Addr>()
                .map_err(|_| bad_value("IPv6", format!("{trimmed:?} is not an IPv6 address")))?
                .octets(),
        ),
        ValueDomain::Decimal { precision, scale } => LiteralValue::Decimal(
            spacestorage_types::DecimalValue::parse(trimmed, precision, scale)
                .map_err(|error| bad_value("Decimal", error.to_string()))?,
        ),
        ValueDomain::Enum8 { mapping } => parse_enum(&mapping, trimmed)?,
        ValueDomain::Enum16 { mapping } => parse_enum(&mapping, trimmed)?,
        ValueDomain::Array { inner, .. } => {
            let body = strip_wrapper(trimmed, '[', ']')?;
            let mut items = Vec::new();
            for element in split_top_level(body) {
                if element.trim().is_empty() {
                    continue;
                }
                items.push(parse_composite_value(inner.as_ref(), element)?);
            }
            LiteralValue::Array(items)
        }
        ValueDomain::Tuple { fields, .. } => {
            let body = strip_wrapper(trimmed, '(', ')')?;
            let parts = split_top_level(body);
            if parts.len() != fields.len() {
                return Err(bad_value(
                    "Tuple",
                    format!("expected {} fields, got {}", fields.len(), parts.len()),
                ));
            }
            let mut items = Vec::with_capacity(fields.len());
            for (field, part) in fields.iter().zip(parts) {
                items.push(parse_composite_value(field, part)?);
            }
            LiteralValue::Tuple(items)
        }
        ValueDomain::Map { key, value, .. } => {
            let body = strip_wrapper(trimmed, '{', '}')?;
            let mut pairs = Vec::new();
            for entry in split_top_level(body) {
                if entry.trim().is_empty() {
                    continue;
                }
                let (raw_key, raw_value) = split_pair(entry)?;
                pairs.push((
                    parse_composite_value(key.as_ref(), raw_key)?,
                    parse_composite_value(value.as_ref(), raw_value)?,
                ));
            }
            LiteralValue::Map(pairs)
        }
        ValueDomain::Json { .. } => LiteralValue::Json(
            serde_json::from_str(trimmed)
                .map_err(|error| bad_value("JSON", error.to_string()))?,
        ),
        ValueDomain::SimpleAggregateFunction { arg, .. } => parse_text_value(*arg, text)?,
        ValueDomain::Bytes => LiteralValue::String(text.to_string()),
        ValueDomain::Timestamp => LiteralValue::DateTime(parse_datetime_seconds(trimmed)?),
        ValueDomain::Jsonb => LiteralValue::Json(
            serde_json::from_str(trimmed)
                .map_err(|error| bad_value("jsonb", error.to_string()))?,
        ),
        ValueDomain::Null => {
            if trimmed.is_empty() || trimmed == "\\N" || trimmed.eq_ignore_ascii_case("NULL") {
                LiteralValue::Null
            } else {
                return Err(bad_value("Null", format!("{trimmed:?} is not NULL")));
            }
        }
        ValueDomain::Histogram | ValueDomain::Vector { .. } => {
            return Err(ColumnarError::not_implemented(
                "format_input",
                format!(
                    "FORMAT input for {} is not implemented",
                    domain.report_name()
                ),
            ))
        }
        ValueDomain::Point
        | ValueDomain::Ring
        | ValueDomain::Polygon
        | ValueDomain::MultiPolygon => {
            return Err(ColumnarError::not_implemented(
                "format_input",
                format!(
                    "FORMAT input for {} is not implemented; the geo text grammar is not machine-parseable in this build",
                    domain.report_name()
                ),
            ))
        }
        ValueDomain::Variant { .. }
        | ValueDomain::Dynamic { .. }
        | ValueDomain::AggregateFunction { .. } => {
            return Err(ColumnarError::not_implemented(
                "format_input",
                format!(
                    "FORMAT input for {} is not implemented",
                    domain.report_name()
                ),
            ))
        }
    })
}

fn bad_value(what: &str, detail: String) -> ColumnarError {
    ColumnarError::bad_argument("format_value", format!("{what}: {detail}"))
}

fn parse_u64(text: &str, what: &str) -> Result<u64, ColumnarError> {
    text.parse::<u64>()
        .map_err(|_| bad_value(what, format!("{text:?} is not a non-negative integer")))
}

fn parse_unsigned(text: &str, max: u64, what: &str) -> Result<u64, ColumnarError> {
    let value = parse_u64(text, what)?;
    if value > max {
        return Err(bad_value(what, format!("{value} is out of range")));
    }
    Ok(value)
}

fn parse_i64(text: &str, what: &str) -> Result<i64, ColumnarError> {
    text.parse::<i64>()
        .map_err(|_| bad_value(what, format!("{text:?} is not an integer")))
}

fn parse_signed(text: &str, min: i16, max: i16, what: &str) -> Result<i16, ColumnarError> {
    Ok(parse_signed_i64(text, i64::from(min), i64::from(max), what)? as i16)
}

fn parse_signed_i64(text: &str, min: i64, max: i64, what: &str) -> Result<i64, ColumnarError> {
    let value = parse_i64(text, what)?;
    if value < min || value > max {
        return Err(bad_value(what, format!("{value} is out of range")));
    }
    Ok(value)
}

fn parse_f64(text: &str) -> Result<f64, ColumnarError> {
    text.parse::<f64>()
        .map_err(|_| bad_value("Float", format!("{text:?} is not a number")))
}

fn parse_enum(
    mapping: &spacestorage_types::EnumMapping,
    text: &str,
) -> Result<LiteralValue, ColumnarError> {
    let value = match mapping.value_for(text) {
        Some(value) => value,
        None => text
            .parse::<i16>()
            .map_err(|_| bad_value("Enum", format!("{text:?} is not a declared name or a value")))?,
    };
    let name = mapping
        .name_for(value)
        .ok_or_else(|| bad_value("Enum", format!("{value} is not a declared value")))?
        .to_string();
    Ok(LiteralValue::Enum { value, name })
}

fn parse_date_days(text: &str) -> Result<i32, ColumnarError> {
    let (year, month, day) = parse_ymd(text)?;
    Ok(spacestorage_types::cql::days_from_civil(year, month, day) as i32)
}

fn parse_ymd(text: &str) -> Result<(i64, i64, i64), ColumnarError> {
    let mut parts = text.split('-');
    let (Some(year), Some(month), Some(day), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(bad_value("Date", format!("{text:?} is not YYYY-MM-DD")));
    };
    let year = year
        .parse::<i64>()
        .map_err(|_| bad_value("Date", format!("{text:?} has a bad year")))?;
    let month = month
        .parse::<i64>()
        .map_err(|_| bad_value("Date", format!("{text:?} has a bad month")))?;
    let day = day
        .parse::<i64>()
        .map_err(|_| bad_value("Date", format!("{text:?} has a bad day")))?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return Err(bad_value("Date", format!("{text:?} is out of range")));
    }
    Ok((year, month, day))
}

/// Split `YYYY-MM-DD[ T]hh:mm:ss[.frac]` into days and seconds-of-day.
fn parse_datetime_seconds(text: &str) -> Result<i64, ColumnarError> {
    if let Ok(seconds) = text.parse::<i64>() {
        return Ok(seconds);
    }
    let (days, seconds) = parse_datetime_seconds_parts(text)?;
    Ok(days * 86_400 + seconds)
}

fn parse_datetime_seconds_parts(text: &str) -> Result<(i64, i64), ColumnarError> {
    let normalized = text.replace('T', " ");
    let mut parts = normalized.splitn(2, ' ');
    let date = parts.next().unwrap_or_default();
    let (year, month, day) = parse_ymd(date)?;
    let time = parts.next().unwrap_or("00:00:00");
    let mut time_parts = time.split(':');
    let hour = time_parts
        .next()
        .unwrap_or("0")
        .parse::<i64>()
        .map_err(|_| bad_value("DateTime", format!("{text:?} has a bad hour")))?;
    let minute = time_parts
        .next()
        .unwrap_or("0")
        .parse::<i64>()
        .map_err(|_| bad_value("DateTime", format!("{text:?} has a bad minute")))?;
    let second_text = time_parts.next().unwrap_or("0");
    let second_text = second_text.split('.').next().unwrap_or("0");
    let second = second_text
        .parse::<i64>()
        .map_err(|_| bad_value("DateTime", format!("{text:?} has a bad second")))?;
    let days = spacestorage_types::cql::days_from_civil(year, month, day);
    Ok((days, hour * 3600 + minute * 60 + second))
}

fn parse_datetime64_ticks(text: &str, precision: u8) -> Result<i64, ColumnarError> {
    if let Ok(ticks) = text.parse::<i64>() {
        return Ok(ticks);
    }
    let normalized = text.replace('T', " ");
    let mut parts = normalized.splitn(2, ' ');
    let date = parts.next().unwrap_or_default();
    let (year, month, day) = parse_ymd(date)?;
    let time = parts.next().unwrap_or("00:00:00");
    let mut time_parts = time.split(':');
    let hour = time_parts
        .next()
        .unwrap_or("0")
        .parse::<i64>()
        .map_err(|_| bad_value("DateTime64", format!("{text:?} has a bad hour")))?;
    let minute = time_parts
        .next()
        .unwrap_or("0")
        .parse::<i64>()
        .map_err(|_| bad_value("DateTime64", format!("{text:?} has a bad minute")))?;
    let second_text = time_parts.next().unwrap_or("0");
    let (second_text, fraction_text) = match second_text.split_once('.') {
        Some((second, fraction)) => (second, fraction),
        None => (second_text, ""),
    };
    let second = second_text
        .parse::<i64>()
        .map_err(|_| bad_value("DateTime64", format!("{text:?} has a bad second")))?;
    let scale = 10i64.checked_pow(u32::from(precision)).unwrap_or(1);
    let mut fraction = 0i64;
    for index in 0..usize::from(precision) {
        let digit = fraction_text
            .as_bytes()
            .get(index)
            .map(|byte| i64::from(byte.saturating_sub(b'0')))
            .filter(|digit| (0..=9).contains(digit))
            .unwrap_or(0);
        fraction = fraction * 10 + digit;
    }
    let days = spacestorage_types::cql::days_from_civil(year, month, day);
    Ok(((days * 86_400 + hour * 3600 + minute * 60 + second) * scale) + fraction)
}

/// Strip one matching wrapper pair.
fn strip_wrapper(text: &str, open: char, close: char) -> Result<&str, ColumnarError> {
    if text.len() >= 2 && text.starts_with(open) && text.ends_with(close) {
        Ok(&text[open.len_utf8()..text.len() - close.len_utf8()])
    } else {
        Err(bad_value(
            "composite",
            format!("{text:?} is not wrapped in {open}{close}"),
        ))
    }
}

/// Split on a top-level separator, honouring nested brackets and single-quoted
/// strings (with backslash escapes).
fn split_top_level(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut in_quote = false;
    let mut escaped = false;
    let mut start = 0usize;
    for (index, ch) in text.char_indices() {
        if in_quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '\'' {
                in_quote = false;
            }
            continue;
        }
        match ch {
            '\'' => in_quote = true,
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            ',' if depth == 0 => {
                out.push(&text[start..index]);
                start = index + ch.len_utf8();
            }
            _ => {}
        }
    }
    out.push(&text[start..]);
    out
}

fn split_pair(text: &str) -> Result<(&str, &str), ColumnarError> {
    let mut depth = 0i32;
    let mut in_quote = false;
    let mut escaped = false;
    for (index, ch) in text.char_indices() {
        if in_quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '\'' {
                in_quote = false;
            }
            continue;
        }
        match ch {
            '\'' => in_quote = true,
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            ':' if depth == 0 => {
                return Ok((&text[..index], &text[index + 1..]));
            }
            _ => {}
        }
    }
    Err(bad_value(
        "Map",
        format!("{text:?} has no top-level ':'"),
    ))
}

fn parse_composite_value(domain: &ValueDomain, raw: &str) -> Result<LiteralValue, ColumnarError> {
    let text = raw.trim();
    if let Some(inner) = text.strip_prefix('\'') {
        return Ok(LiteralValue::String(unquote(inner)?));
    }
    parse_text_value(domain.clone(), text)
}

fn unquote(text: &str) -> Result<String, ColumnarError> {
    let body = text
        .strip_suffix('\'')
        .ok_or_else(|| bad_value("string", format!("{text:?} has no closing quote")))?;
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('\\') => out.push('\\'),
            Some('\'') => out.push('\''),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some(other) => out.push(other),
            None => {
                return Err(bad_value("string", "trailing backslash".into()));
            }
        }
    }
    Ok(out)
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

/// `UUID` lowercase hyphenated text.
pub fn uuid_text(bytes: &[u8; 16]) -> String {
    uuid::Uuid::from_bytes(*bytes).to_string()
}

/// `IPv4` dotted-quad text.
pub fn ipv4_text(value: u32) -> String {
    std::net::Ipv4Addr::from(value).to_string()
}

/// `IPv6` compressed lowercase text.
pub fn ipv6_text(bytes: &[u8; 16]) -> String {
    std::net::Ipv6Addr::from(*bytes).to_string()
}

/// `DateTime64(p[, tz])` text: fixed fraction digits and the declared offset.
pub fn datetime64_text(ticks: i64, precision: u8, offset_minutes: i16) -> String {
    let scale = 10i64.checked_pow(u32::from(precision)).unwrap_or(1);
    let local_ticks = ticks.saturating_add(i64::from(offset_minutes) * 60 * scale);
    let seconds = local_ticks.div_euclid(scale);
    let fraction = local_ticks.rem_euclid(scale);
    let mut text = datetime_text(seconds);
    if precision > 0 {
        text.push('.');
        text.push_str(&format!("{fraction:0width$}", width = precision as usize));
    }
    text
}

fn point_text(point: &[f64; 2]) -> String {
    format!("({},{})", point[0], point[1])
}

fn ring_text(points: &[[f64; 2]]) -> String {
    let body = points
        .iter()
        .map(point_text)
        .collect::<Vec<_>>()
        .join(",");
    format!("[{body}]")
}

fn polygon_text(rings: &[Vec<[f64; 2]>]) -> String {
    let body = rings.iter().map(|ring| ring_text(ring)).collect::<Vec<_>>().join(",");
    format!("[{body}]")
}

fn multipolygon_text(polygons: &[Vec<Vec<[f64; 2]>>]) -> String {
    let body = polygons
        .iter()
        .map(|polygon| polygon_text(polygon))
        .collect::<Vec<_>>()
        .join(",");
    format!("[{body}]")
}

/// Canonical text for a scalar (used by CSV/TSV and JSON strings).
pub fn value_text(domain: ValueDomain, value: &LiteralValue) -> Result<String, ColumnarError> {
    Ok(match (domain, value) {
        (_, LiteralValue::Null) => "\\N".to_string(),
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
        (ValueDomain::DateTime64 { precision, timezone }, LiteralValue::DateTime64 { ticks, precision: _ }) => {
            let offset = timezone.map(|zone| zone.offset_minutes()).unwrap_or(0);
            datetime64_text(*ticks, precision, offset)
        }
        (_, LiteralValue::DateTime64 { ticks, precision }) => datetime64_text(*ticks, *precision, 0),
        (_, LiteralValue::UInt128(v)) => v.to_string(),
        (_, LiteralValue::Int128(v)) => v.to_string(),
        (_, LiteralValue::UInt256(v)) => v.to_decimal_string(),
        (_, LiteralValue::Int256(v)) => v.to_decimal_string(),
        (_, LiteralValue::Float32(v)) => {
            if v.is_finite() {
                format!("{v}")
            } else {
                return Err(ColumnarError::Format {
                    what: "nan_inf".into(),
                    detail: format!("{v} has no text form"),
                });
            }
        }
        (_, LiteralValue::Bool(v)) => if *v { "true" } else { "false" }.to_string(),
        (_, LiteralValue::Uuid(v)) => uuid_text(v),
        (_, LiteralValue::Ipv4(v)) => ipv4_text(*v),
        (_, LiteralValue::Ipv6(v)) => ipv6_text(v),
        (_, LiteralValue::Date32(days)) => date_text(*days),
        (_, LiteralValue::Decimal(v)) => v.to_text(),
        (_, LiteralValue::Enum { name, .. }) => name.clone(),
        (_, LiteralValue::Point(point)) => point_text(point),
        (_, LiteralValue::Ring(points)) => ring_text(points),
        (_, LiteralValue::Polygon(rings)) => polygon_text(rings),
        (_, LiteralValue::MultiPolygon(polygons)) => multipolygon_text(polygons),
        (ValueDomain::Array { inner, .. }, LiteralValue::Array(items)) => {
            let body = items
                .iter()
                .map(|item| composite_text(inner.as_ref(), item))
                .collect::<Result<Vec<_>, _>>()?
                .join(",");
            format!("[{body}]")
        }
        (ValueDomain::Tuple { fields, .. }, LiteralValue::Tuple(items)) => {
            let body = fields
                .iter()
                .zip(items.iter())
                .map(|(field, item)| composite_text(field, item))
                .collect::<Result<Vec<_>, _>>()?
                .join(",");
            format!("({body})")
        }
        (ValueDomain::Map { key, value: val, .. }, LiteralValue::Map(pairs)) => {
            let body = pairs
                .iter()
                .map(|(k, v)| {
                    Ok(format!(
                        "{}:{}",
                        composite_text(key.as_ref(), k)?,
                        composite_text(val.as_ref(), v)?
                    ))
                })
                .collect::<Result<Vec<String>, ColumnarError>>()?
                .join(",");
            format!("{{{body}}}")
        }
        (_, LiteralValue::Json(value)) => serde_json::to_string(value).map_err(|error| {
            ColumnarError::Format {
                what: "json_text".into(),
                detail: error.to_string(),
            }
        })?,
        (_, LiteralValue::Variant { value, .. } | LiteralValue::Dynamic { value, .. }) => {
            value_text(value.domain(), value)?
        }
        (_, LiteralValue::Bson(_)) => {
            return Err(ColumnarError::Format {
                what: "document_literal".into(),
                detail: "a BSON document literal has no columnar text form".into(),
            });
        }
        (
            _,
            LiteralValue::AggregateState {
                function,
                version,
                values,
            },
        ) => {
            let payload = serde_json::to_string(&(function, version, values)).map_err(|error| {
                ColumnarError::Format {
                    what: "aggregate_state_text".into(),
                    detail: error.to_string(),
                }
            })?;
            hex_text(payload.as_bytes())
        }
        (
            _,
            LiteralValue::Array(_)
            | LiteralValue::Tuple(_)
            | LiteralValue::Map(_),
        ) => {
            return Err(ColumnarError::Format {
                what: "composite_domain".into(),
                detail: "composite value does not match its declared domain".into(),
            });
        }
    })
}

fn hex_text(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// ClickHouse text for one composite element: scalars recurse through
/// [`value_text`], strings are single-quoted with `\\` and `\'` escaping.
fn composite_text(domain: &ValueDomain, value: &LiteralValue) -> Result<String, ColumnarError> {
    if let LiteralValue::String(text) = value {
        return Ok(quote_text(text));
    }
    value_text(domain.clone(), value)
}

fn quote_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('\'');
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push('\'');
    out
}

/// The ClickHouse value encoding shared by Native and RowBinary (`§4`).
pub fn encode_wire_value(
    domain: ValueDomain,
    value: &LiteralValue,
    out: &mut Vec<u8>,
) -> Result<(), ColumnarError> {
    match (domain, value) {
        (ValueDomain::Nullable { inner }, value) => match value {
            LiteralValue::Null => {
                // ClickHouse RowBinary `Nullable(T)`: a 1-byte null flag
                // followed by the placeholder value (`FR-CH-047`).
                out.push(1);
                let placeholder = crate::plain::placeholder_value(inner.as_ref());
                encode_wire_value((*inner).clone(), &placeholder, out)?;
            }
            other => {
                out.push(0);
                encode_wire_value((*inner).clone(), other, out)?;
            }
        },
        // `LowCardinality(T)` is a dictionary detail local to the column; the
        // wire value is `T`'s value (`FR-CH-048`).
        (ValueDomain::LowCardinality { inner, .. }, value) => {
            encode_wire_value((*inner).clone(), value, out)?;
        }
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
        (ValueDomain::Uint128, LiteralValue::UInt128(v)) => out.extend_from_slice(&v.to_le_bytes()),
        (ValueDomain::Int128, LiteralValue::Int128(v)) => out.extend_from_slice(&v.to_le_bytes()),
        (ValueDomain::Uint256, LiteralValue::UInt256(v)) => out.extend_from_slice(&v.to_le_bytes()),
        (ValueDomain::Int256, LiteralValue::Int256(v)) => out.extend_from_slice(&v.to_le_bytes()),
        (ValueDomain::Float32, LiteralValue::Float32(v)) => out.extend_from_slice(&v.to_le_bytes()),
        (ValueDomain::Bool, LiteralValue::Bool(v)) => out.push(u8::from(*v)),
        (ValueDomain::Uuid, LiteralValue::Uuid(v)) => out.extend_from_slice(v),
        (ValueDomain::Ipv4, LiteralValue::Ipv4(v)) => out.extend_from_slice(&v.to_le_bytes()),
        (ValueDomain::Ipv6, LiteralValue::Ipv6(v)) => out.extend_from_slice(v),
        (ValueDomain::Date32, LiteralValue::Date32(v)) => out.extend_from_slice(&v.to_le_bytes()),
        (ValueDomain::DateTime64 { .. }, LiteralValue::DateTime64 { ticks, .. }) => {
            out.extend_from_slice(&ticks.to_le_bytes())
        }
        (ValueDomain::Decimal { precision, scale }, LiteralValue::Decimal(v)) => {
            if v.precision != precision || v.scale != scale {
                return Err(ColumnarError::bad_argument(
                    "decimal_domain",
                    format!("value is Decimal({}, {}) but column is Decimal({precision}, {scale})", v.precision, v.scale),
                ));
            }
            v.check_range().map_err(|error| ColumnarError::bad_argument("decimal_range", error.to_string()))?;
            let width = crate::plain::decimal_width(precision);
            out.extend_from_slice(&v.coefficient.to_le_bytes()[..width]);
        }
        (ValueDomain::Enum8 { mapping }, LiteralValue::Enum { value, name }) => {
            if mapping.name_for(*value) != Some(name.as_str()) {
                return Err(ColumnarError::bad_argument("enum_value", format!("Enum value {value} is not declared as {name:?}")));
            }
            out.push(i8::try_from(*value).map_err(|_| out_of_range("Enum8", 0))? as u8);
        }
        (ValueDomain::Enum16 { mapping }, LiteralValue::Enum { value, name }) => {
            if mapping.name_for(*value) != Some(name.as_str()) {
                return Err(ColumnarError::bad_argument("enum_value", format!("Enum value {value} is not declared as {name:?}")));
            }
            out.extend_from_slice(&value.to_le_bytes());
        }
        (ValueDomain::Point, LiteralValue::Point(point)) => {
            out.extend_from_slice(&point[0].to_le_bytes());
            out.extend_from_slice(&point[1].to_le_bytes());
        }
        (ValueDomain::Ring, LiteralValue::Ring(points)) => put_geo_points(out, points),
        (ValueDomain::Polygon, LiteralValue::Polygon(rings)) => {
            put_varint(out, rings.len() as u64);
            for ring in rings {
                put_geo_points(out, ring);
            }
        }
        (ValueDomain::MultiPolygon, LiteralValue::MultiPolygon(polygons)) => {
            put_varint(out, polygons.len() as u64);
            for polygon in polygons {
                put_varint(out, polygon.len() as u64);
                for ring in polygon {
                    put_geo_points(out, ring);
                }
            }
        }
        (ValueDomain::Array { inner, .. }, LiteralValue::Array(items)) => {
            put_varint(out, items.len() as u64);
            for item in items {
                encode_wire_value(inner.as_ref().clone(), item, out)?;
            }
        }
        (ValueDomain::Tuple { fields, .. }, LiteralValue::Tuple(items)) => {
            if fields.len() != items.len() {
                return Err(ColumnarError::bad_argument(
                    "tuple_arity",
                    format!("domain has {} fields, value has {}", fields.len(), items.len()),
                ));
            }
            for (field, item) in fields.iter().zip(items.iter()) {
                encode_wire_value(field.clone(), item, out)?;
            }
        }
        (ValueDomain::Map { key, value: val, .. }, LiteralValue::Map(pairs)) => {
            put_varint(out, pairs.len() as u64);
            for (k, v) in pairs {
                encode_wire_value(key.as_ref().clone(), k, out)?;
                encode_wire_value(val.as_ref().clone(), v, out)?;
            }
        }
        (ValueDomain::Json { .. }, LiteralValue::Json(value)) => {
            let text = serde_json::to_vec(value).map_err(|error| ColumnarError::bad_argument(
                "json_encode",
                error.to_string(),
            ))?;
            put_varint(out, text.len() as u64);
            out.extend_from_slice(&text);
        }
        (
            ValueDomain::Variant { .. } | ValueDomain::Dynamic { .. },
            LiteralValue::Variant { type_name, value } | LiteralValue::Dynamic { type_name, value },
        ) => {
            put_wire_string(out, type_name);
            let domain = value.domain();
            let json = serde_json::to_vec(&domain).map_err(|error| {
                ColumnarError::bad_argument("variant_domain", error.to_string())
            })?;
            put_varint(out, json.len() as u64);
            out.extend_from_slice(&json);
            encode_wire_value(domain, value, out)?;
        }
        (
            ValueDomain::AggregateFunction { function, .. },
            LiteralValue::AggregateState {
                function: stored,
                version,
                values,
            },
        ) => {
            if !function.eq_ignore_ascii_case(stored) {
                return Err(ColumnarError::bad_argument(
                    "aggregate_state_function",
                    format!("column is {function} but the state is {stored}"),
                ));
            }
            let payload = serde_json::to_vec(&(stored, version, values)).map_err(|error| {
                ColumnarError::bad_argument("aggregate_state_encode", error.to_string())
            })?;
            out.push(*version);
            put_varint(out, payload.len() as u64);
            out.extend_from_slice(&payload);
        }
        (ValueDomain::SimpleAggregateFunction { arg, .. }, value) => {
            encode_wire_value((*arg).clone(), value, out)?;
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

fn put_geo_points(out: &mut Vec<u8>, points: &[[f64; 2]]) {
    put_varint(out, points.len() as u64);
    for point in points {
        out.extend_from_slice(&point[0].to_le_bytes());
        out.extend_from_slice(&point[1].to_le_bytes());
    }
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
        assert!(format!("{error}").to_lowercase().contains("orc"));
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
