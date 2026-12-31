//! CQL native protocol v4 codec: request decoding and response encoding.
//!
//! This module is the wire layer of the real engine. It implements the complete
//! v4 message set used by production drivers — `STARTUP`, `OPTIONS`,
//! `AUTH_RESPONSE`, `QUERY`, `PREPARE`, `EXECUTE`, `BATCH`, `REGISTER` — and
//! every response kind (`RESULT` void/rows/set-keyspace/prepared/schema-change,
//! `ERROR` with its typed payloads). Values are the protocol serialization for
//! the declared column type produced by the executor, so this layer only frames
//! them.
//!
//! Both v4 and v5 are decoded here; the v5 frame layer (CRC24/CRC32, LZ4 and
//! envelope splitting) lives in [`crate::framing`]. v5 adds `[int]` query
//! flags, the keyspace/`now_in_seconds` options, the PREPARE flag block and a
//! result-set metadata id on `PREPARED`/`EXECUTE`.

use crate::ast::BatchKind;
use crate::engine::{Consistency, Prepared};
use crate::error::{CassandraError, Result};
use crate::exec::{ChangeType, ColumnSpec, ExecResult, RowSet, SchemaChange, SchemaTarget};
use crate::frame::{
    FrameError, OP_EVENT, OP_RESULT, encode_frame, read_bytes, read_long_string, read_short_bytes,
    read_string, response_version, write_bytes, write_null_bytes, write_string, write_string_list,
};
use spacestorage_types::CqlType;

// ---------------------------------------------------------------------------
// Protocol constants
// ---------------------------------------------------------------------------

pub const RESULT_VOID: i32 = 0x0001;
pub const RESULT_ROWS: i32 = 0x0002;
pub const RESULT_SET_KEYSPACE: i32 = 0x0003;
pub const RESULT_PREPARED: i32 = 0x0004;
pub const RESULT_SCHEMA_CHANGE: i32 = 0x0005;

/// Metadata flag: one table spec shared by every column.
pub const META_GLOBAL_TABLES_SPEC: i32 = 0x0001;
/// Metadata flag: more pages are available.
pub const META_HAS_MORE_PAGES: i32 = 0x0002;
/// Metadata flag: no column metadata is included.
pub const META_NO_METADATA: i32 = 0x0004;
/// Metadata flag: the cached result metadata is stale (v5).
pub const META_METADATA_CHANGED: i32 = 0x0008;

/// Query-flag bits. v4 carries them in one byte, v5 in an `[int]`.
const QF_VALUES: u32 = 0x01;
const QF_SKIP_METADATA: u32 = 0x02;
const QF_PAGE_SIZE: u32 = 0x04;
const QF_PAGING_STATE: u32 = 0x08;
const QF_SERIAL_CONSISTENCY: u32 = 0x10;
const QF_DEFAULT_TIMESTAMP: u32 = 0x20;
const QF_NAMES_FOR_VALUES: u32 = 0x40;
/// v5 only.
const QF_KEYSPACE: u32 = 0x80;
const QF_NOW_IN_SECONDS: u32 = 0x100;
const QF_PAGE_SIZE_BYTES: u32 = 0x400;

/// Envelope header flag: the client wants this request traced.
pub const HEADER_TRACING: u8 = 0x02;
/// Envelope header flag: a `[bytes map]` custom payload prefixes the body.
pub const HEADER_CUSTOM_PAYLOAD: u8 = 0x04;
/// Envelope header flag: the response carries a `[string list]` of warnings.
pub const HEADER_WARNINGS: u8 = 0x08;

pub const BATCH_LOGGED: u8 = 0;
pub const BATCH_UNLOGGED: u8 = 1;
pub const BATCH_COUNTER: u8 = 2;

pub const TYPE_CUSTOM: i16 = 0x0000;
pub const TYPE_ASCII: i16 = 0x0001;
pub const TYPE_BIGINT: i16 = 0x0002;
pub const TYPE_BLOB: i16 = 0x0003;
pub const TYPE_BOOLEAN: i16 = 0x0004;
pub const TYPE_COUNTER: i16 = 0x0005;
pub const TYPE_DECIMAL: i16 = 0x0006;
pub const TYPE_DOUBLE: i16 = 0x0007;
pub const TYPE_FLOAT: i16 = 0x0008;
pub const TYPE_INT: i16 = 0x0009;
/// `0x000A` is the legacy Java text alias and is absent from the published
/// wire table, so this build must never emit it (FR-CNP-045).
pub const TYPE_TIMESTAMP: i16 = 0x000B;
pub const TYPE_UUID: i16 = 0x000C;
pub const TYPE_VARCHAR: i16 = 0x000D;
pub const TYPE_VARINT: i16 = 0x000E;
pub const TYPE_TIMEUUID: i16 = 0x000F;
pub const TYPE_INET: i16 = 0x0010;
pub const TYPE_DATE: i16 = 0x0011;
pub const TYPE_TIME: i16 = 0x0012;
pub const TYPE_SMALLINT: i16 = 0x0013;
pub const TYPE_TINYINT: i16 = 0x0014;
pub const TYPE_DURATION: i16 = 0x0015;
pub const TYPE_LIST: i16 = 0x0020;
pub const TYPE_MAP: i16 = 0x0021;
pub const TYPE_SET: i16 = 0x0022;
pub const TYPE_UDT: i16 = 0x0030;
pub const TYPE_TUPLE: i16 = 0x0031;

/// Wire type id for a declared CQL type.
pub fn type_id(ty: &CqlType) -> i16 {
    match ty {
        CqlType::Ascii => TYPE_ASCII,
        CqlType::Bigint => TYPE_BIGINT,
        CqlType::Blob => TYPE_BLOB,
        CqlType::Boolean => TYPE_BOOLEAN,
        CqlType::Counter => TYPE_COUNTER,
        CqlType::Decimal => TYPE_DECIMAL,
        CqlType::Double => TYPE_DOUBLE,
        CqlType::Duration => TYPE_DURATION,
        CqlType::Float => TYPE_FLOAT,
        CqlType::Inet => TYPE_INET,
        CqlType::Int => TYPE_INT,
        CqlType::Smallint => TYPE_SMALLINT,
        CqlType::Text => TYPE_VARCHAR,
        CqlType::Time => TYPE_TIME,
        CqlType::Timestamp => TYPE_TIMESTAMP,
        CqlType::Timeuuid => TYPE_TIMEUUID,
        CqlType::Tinyint => TYPE_TINYINT,
        CqlType::Uuid => TYPE_UUID,
        CqlType::Varint => TYPE_VARINT,
        CqlType::Date => TYPE_DATE,
        CqlType::List(_) => TYPE_LIST,
        CqlType::Set(_) => TYPE_SET,
        CqlType::Map(..) => TYPE_MAP,
        CqlType::Tuple(_) => TYPE_TUPLE,
        CqlType::Udt { .. } => TYPE_UDT,
        CqlType::Frozen(inner) => type_id(inner),
    }
}

/// Write a `[option]`: the type id plus any nested type descriptors.
pub fn write_type(out: &mut Vec<u8>, ty: &CqlType) {
    if let CqlType::Frozen(inner) = ty {
        return write_type(out, inner);
    }
    out.extend_from_slice(&type_id(ty).to_be_bytes());
    match ty {
        CqlType::List(inner) | CqlType::Set(inner) => write_type(out, inner),
        CqlType::Map(key, value) => {
            write_type(out, key);
            write_type(out, value);
        }
        CqlType::Tuple(fields) => {
            out.extend_from_slice(&(fields.len() as u16).to_be_bytes());
            for field in fields {
                write_type(out, field);
            }
        }
        CqlType::Udt {
            keyspace,
            name,
            fields,
        } => {
            write_string(out, keyspace);
            write_string(out, name);
            out.extend_from_slice(&(fields.len() as u16).to_be_bytes());
            for (field, field_ty) in fields {
                write_string(out, field);
                write_type(out, field_ty);
            }
        }
        _ => {}
    }
}

fn write_column_spec(out: &mut Vec<u8>, column: &ColumnSpec, with_table: bool) {
    if with_table {
        write_string(out, &column.keyspace);
        write_string(out, &column.table);
    }
    write_string(out, &column.name);
    write_type(out, &column.ty);
}

/// `true` when every column belongs to the same table, so the result metadata
/// can use one global table spec.
fn shared_table(columns: &[ColumnSpec]) -> bool {
    match columns.split_first() {
        None => false,
        Some((first, rest)) => rest
            .iter()
            .all(|c| c.keyspace == first.keyspace && c.table == first.table),
    }
}

// ---------------------------------------------------------------------------
// Requests
// ---------------------------------------------------------------------------

/// Per-execution options carried by `QUERY`/`EXECUTE`.
#[derive(Debug, Clone, Default)]
pub struct QueryOptions {
    pub consistency: Option<Consistency>,
    pub values: Vec<Option<Vec<u8>>>,
    pub page_size: Option<usize>,
    /// v5 `Page_size_in_bytes`: the page budget is a byte count, not a row count.
    pub page_size_bytes: Option<usize>,
    pub paging_state: Option<Vec<u8>>,
    pub serial_consistency: Option<Consistency>,
    pub timestamp: Option<i64>,
    pub skip_metadata: bool,
    /// v5 `With keyspace`: the statement runs in this keyspace instead of the
    /// connection's current one.
    pub keyspace: Option<String>,
    /// v5 `With now in seconds`: server-side "now" for TTL/tombstone liveness.
    pub now_in_seconds: Option<i32>,
    /// `Custom payload` (header flag `0x04`). The default query handler ignores
    /// it, but it is parsed so framed requests stay in sync.
    pub custom_payload: std::collections::BTreeMap<String, Vec<u8>>,
}

/// One decoded request frame.
#[derive(Debug, Clone)]
pub enum Request {
    Startup(Vec<(String, String)>),
    Options,
    AuthResponse(Option<Vec<u8>>),
    Query {
        query: String,
        options: QueryOptions,
    },
    Prepare {
        query: String,
    },
    Execute {
        id: Vec<u8>,
        options: QueryOptions,
    },
    Batch {
        kind: BatchKind,
        statements: Vec<NativeBatchStatement>,
        options: QueryOptions,
    },
    Register(Vec<String>),
}

/// A batch entry: either a CQL string or a prepared-statement id.
#[derive(Debug, Clone)]
pub enum NativeBatchStatement {
    Text {
        query: String,
        values: Vec<Option<Vec<u8>>>,
    },
    Prepared {
        id: Vec<u8>,
        values: Vec<Option<Vec<u8>>>,
    },
}

fn protocol_error(message: impl Into<String>) -> FrameError {
    FrameError::Protocol(message.into())
}

fn read_string_list(body: &[u8], off: &mut usize) -> std::result::Result<Vec<String>, FrameError> {
    if body.len() < *off + 2 {
        return Err(protocol_error("short string list"));
    }
    let count = u16::from_be_bytes([body[*off], body[*off + 1]]) as usize;
    *off += 2;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        out.push(read_string(body, off)?);
    }
    Ok(out)
}

fn read_consistency(body: &[u8], off: &mut usize) -> std::result::Result<u16, FrameError> {
    if body.len() < *off + 2 {
        return Err(protocol_error("short consistency"));
    }
    let value = u16::from_be_bytes([body[*off], body[*off + 1]]);
    *off += 2;
    Ok(value)
}

pub fn consistency_from_wire(value: u16) -> Option<Consistency> {
    Some(match value {
        0x0000 => Consistency::Any,
        0x0001 => Consistency::One,
        0x0002 => Consistency::Two,
        0x0003 => Consistency::Three,
        0x0004 => Consistency::Quorum,
        0x0005 => Consistency::All,
        0x0006 => Consistency::LocalQuorum,
        0x0007 => Consistency::EachQuorum,
        0x0008 => Consistency::Serial,
        0x0009 => Consistency::LocalSerial,
        0x000A => Consistency::LocalOne,
        _ => return None,
    })
}

/// Decode a `[value]` (int-length bytes, `-1` for null).
fn read_value(body: &[u8], off: &mut usize) -> std::result::Result<Option<Vec<u8>>, FrameError> {
    read_bytes(body, off)
}

fn read_value_list(
    body: &[u8],
    off: &mut usize,
) -> std::result::Result<Vec<Option<Vec<u8>>>, FrameError> {
    if body.len() < *off + 2 {
        return Err(protocol_error("short value count"));
    }
    let count = u16::from_be_bytes([body[*off], body[*off + 1]]) as usize;
    *off += 2;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        out.push(read_value(body, off)?);
    }
    Ok(out)
}

fn read_named_values(
    body: &[u8],
    off: &mut usize,
) -> std::result::Result<(Vec<String>, Vec<Option<Vec<u8>>>), FrameError> {
    if body.len() < *off + 2 {
        return Err(protocol_error("short named value count"));
    }
    let count = u16::from_be_bytes([body[*off], body[*off + 1]]) as usize;
    *off += 2;
    let mut names = Vec::with_capacity(count);
    let mut values = Vec::with_capacity(count);
    for _ in 0..count {
        names.push(read_string(body, off)?);
        values.push(read_value(body, off)?);
    }
    Ok((names, values))
}

fn read_i32(body: &[u8], off: &mut usize) -> std::result::Result<i32, FrameError> {
    if body.len() < *off + 4 {
        return Err(protocol_error("short int"));
    }
    let value = i32::from_be_bytes([
        body[*off],
        body[*off + 1],
        body[*off + 2],
        body[*off + 3],
    ]);
    *off += 4;
    Ok(value)
}

fn read_i64(body: &[u8], off: &mut usize) -> std::result::Result<i64, FrameError> {
    if body.len() < *off + 8 {
        return Err(protocol_error("short long"));
    }
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&body[*off..*off + 8]);
    *off += 8;
    Ok(i64::from_be_bytes(bytes))
}

fn read_u8(body: &[u8], off: &mut usize) -> std::result::Result<u8, FrameError> {
    if body.len() < *off + 1 {
        return Err(protocol_error("short byte"));
    }
    let value = body[*off];
    *off += 1;
    Ok(value)
}

/// Decode the `<query_parameters>` block shared by `QUERY` and `EXECUTE`.
///
/// v4 stores the flag bitmap in one byte; v5 uses an `[int]` and adds the
/// keyspace, `now_in_seconds` and byte-budgeted paging bits.
fn read_query_options(
    body: &[u8],
    off: &mut usize,
    major: u8,
) -> std::result::Result<QueryOptions, FrameError> {
    let mut options = QueryOptions::default();
    options.consistency = consistency_from_wire(read_consistency(body, off)?);
    let flags = if major >= 5 {
        read_i32(body, off)? as u32
    } else {
        read_u8(body, off)? as u32
    };
    if flags & QF_VALUES != 0 {
        if flags & QF_NAMES_FOR_VALUES != 0 {
            let (_, values) = read_named_values(body, off)?;
            options.values = values;
        } else {
            options.values = read_value_list(body, off)?;
        }
    }
    if flags & QF_PAGE_SIZE != 0 {
        let size = read_i32(body, off)?;
        // Cassandra refuses a zero page size and rejects negative ones while
        // decoding `PageSize`; paging is disabled by omitting the flag.
        if size == 0 {
            return Err(protocol_error("The page size cannot be 0"));
        }
        if size < 0 {
            return Err(protocol_error("The page size must be positive"));
        }
        // `QF_PAGE_SIZE_BYTES` (`0x400`) adds no fields of its own: it retypes
        // the single size read under `QF_PAGE_SIZE` (`0x04`), so on its own it
        // decodes nothing and leaves paging disabled. T021 pins this.
        if flags & QF_PAGE_SIZE_BYTES != 0 {
            options.page_size_bytes = Some(size as usize);
        } else {
            options.page_size = Some(size as usize);
        }
    }
    if flags & QF_PAGING_STATE != 0 {
        options.paging_state = read_bytes(body, off)?;
    }
    if flags & QF_SERIAL_CONSISTENCY != 0 {
        options.serial_consistency = consistency_from_wire(read_consistency(body, off)?);
    }
    if flags & QF_DEFAULT_TIMESTAMP != 0 {
        options.timestamp = Some(read_i64(body, off)?);
    }
    if flags & QF_KEYSPACE != 0 {
        options.keyspace = Some(read_string(body, off)?);
    }
    if flags & QF_NOW_IN_SECONDS != 0 {
        options.now_in_seconds = Some(read_i32(body, off)?);
    }
    options.skip_metadata = flags & QF_SKIP_METADATA != 0;
    Ok(options)
}

/// `[bytes map]`: `[short n]` then `n` times `[string]` key and `[bytes]` value.
fn read_bytes_map(
    body: &[u8],
    off: &mut usize,
) -> std::result::Result<std::collections::BTreeMap<String, Vec<u8>>, FrameError> {
    if body.len() < *off + 2 {
        return Err(protocol_error("short custom payload"));
    }
    let count = u16::from_be_bytes([body[*off], body[*off + 1]]) as usize;
    *off += 2;
    let mut map = std::collections::BTreeMap::new();
    for _ in 0..count {
        let key = read_string(body, off)?;
        let value = read_bytes(body, off)?.unwrap_or_default();
        map.insert(key, value);
    }
    Ok(map)
}

/// Custom payloads prefix `QUERY`, `PREPARE`, `EXECUTE` and `BATCH` bodies.
fn read_custom_payload(
    body: &[u8],
    off: &mut usize,
    header_flags: u8,
) -> std::result::Result<std::collections::BTreeMap<String, Vec<u8>>, FrameError> {
    if header_flags & HEADER_CUSTOM_PAYLOAD != 0 {
        read_bytes_map(body, off)
    } else {
        Ok(Default::default())
    }
}

/// Decode a `QUERY` body.
pub fn decode_query(
    major: u8,
    body: &[u8],
    header_flags: u8,
) -> std::result::Result<(String, QueryOptions), FrameError> {
    let mut off = 0;
    let custom_payload = read_custom_payload(body, &mut off, header_flags)?;
    let query = read_long_string(body, &mut off)?;
    let mut options = read_query_options(body, &mut off, major)?;
    options.custom_payload = custom_payload;
    Ok((query, options))
}

/// Decode a `PREPARE` body. v5 adds `<flags>[<keyspace>]` after the query.
pub fn decode_prepare(
    major: u8,
    body: &[u8],
    header_flags: u8,
) -> std::result::Result<(String, Option<String>), FrameError> {
    let mut off = 0;
    let _custom_payload = read_custom_payload(body, &mut off, header_flags)?;
    let query = read_long_string(body, &mut off)?;
    if major < 5 {
        return Ok((query, None));
    }
    let flags = read_i32(body, &mut off)? as u32;
    let keyspace = if flags & 0x01 != 0 {
        Some(read_string(body, &mut off)?)
    } else {
        None
    };
    Ok((query, keyspace))
}

/// Decode an `EXECUTE` body.
pub fn decode_execute(
    major: u8,
    body: &[u8],
    header_flags: u8,
) -> std::result::Result<(Vec<u8>, Option<Vec<u8>>, QueryOptions), FrameError> {
    let mut off = 0;
    let custom_payload = read_custom_payload(body, &mut off, header_flags)?;
    let id = read_short_bytes(body, &mut off)?
        .ok_or_else(|| protocol_error("missing prepared statement id"))?;
    // v5 inserts the result set metadata id between the statement id and the
    // query parameters. It is a plain `[bytes]` (null is allowed).
    let metadata_id = if major >= 5 {
        read_bytes(body, &mut off)?
    } else {
        None
    };
    let mut options = read_query_options(body, &mut off, major)?;
    options.custom_payload = custom_payload;
    Ok((id, metadata_id, options))
}

/// Decode a `BATCH` body.
pub fn decode_batch(
    major: u8,
    body: &[u8],
    header_flags: u8,
) -> std::result::Result<(BatchKind, Vec<NativeBatchStatement>, QueryOptions), FrameError> {
    let mut off = 0;
    let custom_payload = read_custom_payload(body, &mut off, header_flags)?;
    let kind = match read_u8(body, &mut off)? {
        BATCH_LOGGED => BatchKind::Logged,
        BATCH_UNLOGGED => BatchKind::Unlogged,
        BATCH_COUNTER => BatchKind::Counter,
        other => return Err(protocol_error(format!("unknown batch type {other}"))),
    };
    if body.len() < off + 2 {
        return Err(protocol_error("short batch statement count"));
    }
    let count = u16::from_be_bytes([body[off], body[off + 1]]) as usize;
    off += 2;
    let mut statements = Vec::with_capacity(count);
    for _ in 0..count {
        let kind_byte = read_u8(body, &mut off)?;
        match kind_byte {
            0 => {
                let query = read_long_string(body, &mut off)?;
                let values = read_value_list(body, &mut off)?;
                statements.push(NativeBatchStatement::Text { query, values });
            }
            1 => {
                let id = read_short_bytes(body, &mut off)?
                    .ok_or_else(|| protocol_error("missing batch statement id"))?;
                let values = read_value_list(body, &mut off)?;
                statements.push(NativeBatchStatement::Prepared { id, values });
            }
            other => {
                return Err(protocol_error(format!(
                    "unknown batch statement kind {other}"
                )));
            }
        }
    }
    let mut options = read_query_options(body, &mut off, major)?;
    options.custom_payload = custom_payload;
    Ok((kind, statements, options))
}

/// Decode a `REGISTER` body.
pub fn decode_register(body: &[u8]) -> std::result::Result<Vec<String>, FrameError> {
    let mut off = 0;
    let events = read_string_list(body, &mut off)?;
    let mut out = Vec::with_capacity(events.len());
    for event in events {
        // Cassandra maps the strings to its event enum and rejects anything
        // else, so a typo is a protocol error rather than a silent no-op.
        let upper = event.to_ascii_uppercase();
        if !matches!(
            upper.as_str(),
            "TOPOLOGY_CHANGE" | "STATUS_CHANGE" | "SCHEMA_CHANGE"
        ) {
            return Err(protocol_error(format!("invalid event type `{event}`")));
        }
        out.push(upper);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Responses
// ---------------------------------------------------------------------------

/// RESULT: set keyspace.
pub fn encode_set_keyspace(version: u8, stream: i16, keyspace: &str) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&RESULT_SET_KEYSPACE.to_be_bytes());
    write_string(&mut body, keyspace);
    encode_frame(response_version(version), stream, OP_RESULT, 0, &body)
}

/// RESULT: void.
pub fn encode_void(version: u8, stream: i16) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&RESULT_VOID.to_be_bytes());
    encode_frame(response_version(version), stream, OP_RESULT, 0, &body)
}

/// RESULT: rows, honouring `SKIP_METADATA` and paging.
pub fn encode_rows(
    version: u8,
    stream: i16,
    rows: &RowSet,
    skip_metadata: bool,
    metadata_changed: bool,
) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&RESULT_ROWS.to_be_bytes());
    let metadata = metadata_block(
        &rows.columns,
        skip_metadata,
        metadata_changed,
        rows.paging_state.as_ref(),
    );
    body.extend_from_slice(&metadata);
    body.extend_from_slice(&(rows.rows.len() as i32).to_be_bytes());
    for row in &rows.rows {
        for cell in row {
            match cell {
                Some(bytes) => write_bytes(&mut body, bytes),
                None => write_null_bytes(&mut body),
            }
        }
    }
    crate::frame::encode_frame_owned(response_version(version), stream, OP_RESULT, 0, body)
}

fn metadata_block(
    columns: &[ColumnSpec],
    skip_metadata: bool,
    metadata_changed: bool,
    paging_state: Option<&Vec<u8>>,
) -> Vec<u8> {
    let mut out = Vec::new();
    let global = !columns.is_empty() && shared_table(columns);
    let mut flags = 0i32;
    if global {
        flags |= META_GLOBAL_TABLES_SPEC;
    }
    if paging_state.is_some() {
        flags |= META_HAS_MORE_PAGES;
    }
    if columns.is_empty() || (skip_metadata && !metadata_changed) {
        flags |= META_NO_METADATA;
    }
    if metadata_changed {
        flags |= META_METADATA_CHANGED;
    }
    out.extend_from_slice(&flags.to_be_bytes());
    out.extend_from_slice(&(columns.len() as i32).to_be_bytes());
    // The protocol puts the paging state between the column count and the
    // table/column specs, and the new metadata id right after it whenever the
    // Metadata_changed flag is set.
    if let Some(state) = paging_state {
        write_bytes(&mut out, state);
    }
    if metadata_changed {
        crate::frame::write_short_bytes(&mut out, &result_metadata_id(columns));
    }
    if flags & META_NO_METADATA != 0 {
        return out;
    }
    if global {
        write_string(&mut out, &columns[0].keyspace);
        write_string(&mut out, &columns[0].table);
    }
    for column in columns {
        write_column_spec(&mut out, column, !global);
    }
    out
}

/// RESULT: prepared. `pk_indexes` are bind-marker positions that form the
/// partition key, which drivers use for token-aware routing.
/// Stable identifier of a result metadata block. The protocol says MD5; a
/// truncated SHA-256 is just as opaque to drivers and avoids a new dependency.
/// It changes whenever the result columns change, which is what `EXECUTE`
/// compares to decide whether the client's cached metadata is stale.
pub fn result_metadata_id(columns: &[ColumnSpec]) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(metadata_block(columns, false, false, None));
    hasher.finalize()[..16].to_vec()
}

pub fn encode_prepared(
    version: u8,
    stream: i16,
    prepared: &Prepared,
    pk_indexes: &[u16],
) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&RESULT_PREPARED.to_be_bytes());
    crate::frame::write_short_bytes(&mut body, &prepared.id);
    // v5 answers carry the result set metadata id after the statement id; a
    // driver echoes it back in EXECUTE so the server knows whether the client's
    // cached metadata is still current.
    if version & 0x7f >= 5 {
        crate::frame::write_bytes(&mut body, &result_metadata_id(&prepared.result_columns));
    }
    // Prepared metadata: no paging, global table spec when possible.
    let global = !prepared.bind_columns.is_empty() && shared_table(&prepared.bind_columns);
    let flags = if global { META_GLOBAL_TABLES_SPEC } else { 0 };
    body.extend_from_slice(&flags.to_be_bytes());
    body.extend_from_slice(&(prepared.bind_columns.len() as i32).to_be_bytes());
    body.extend_from_slice(&(pk_indexes.len() as i32).to_be_bytes());
    for index in pk_indexes {
        body.extend_from_slice(&index.to_be_bytes());
    }
    if global {
        write_string(&mut body, &prepared.bind_columns[0].keyspace);
        write_string(&mut body, &prepared.bind_columns[0].table);
    }
    for column in &prepared.bind_columns {
        write_column_spec(&mut body, column, !global);
    }
    // Result metadata.
    body.extend_from_slice(&metadata_block(&prepared.result_columns, false, false, None));
    encode_frame(response_version(version), stream, OP_RESULT, 0, &body)
}

/// `[inet]`: a one-byte address length followed by the address bytes.
fn write_inet(out: &mut Vec<u8>, address: std::net::IpAddr) {
    match address {
        std::net::IpAddr::V4(v4) => {
            out.push(4);
            out.extend_from_slice(&v4.octets());
        }
        std::net::IpAddr::V6(v6) => {
            out.push(16);
            out.extend_from_slice(&v6.octets());
        }
    }
}

/// `EVENT`: pushed on stream `-1` to clients that registered for the type.
pub fn encode_event(version: u8, event: &crate::events::ServerEvent) -> Vec<u8> {
    use crate::events::ServerEvent;
    let mut body = Vec::new();
    write_string(&mut body, event.event_type());
    match event {
        ServerEvent::Topology { change, address } => {
            write_string(&mut body, change.as_str());
            write_inet(&mut body, *address);
        }
        ServerEvent::Status { change, address } => {
            write_string(&mut body, change.as_str());
            write_inet(&mut body, *address);
        }
        ServerEvent::Schema(change) => {
            write_string(&mut body, change.change.as_str());
            write_string(&mut body, change.target.as_str());
            match change.target {
                crate::exec::SchemaTarget::Keyspace => write_string(&mut body, &change.keyspace),
                crate::exec::SchemaTarget::Table | crate::exec::SchemaTarget::Type => {
                    write_string(&mut body, &change.keyspace);
                    write_string(&mut body, &change.object);
                }
                crate::exec::SchemaTarget::Function | crate::exec::SchemaTarget::Aggregate => {
                    write_string(&mut body, &change.keyspace);
                    write_string(&mut body, &change.object);
                    // No user-defined function signatures are modelled.
                    write_string_list(&mut body, &[]);
                }
            }
        }
    }
    encode_frame(response_version(version), -1, OP_EVENT, 0, &body)
}

/// RESULT: schema change.
pub fn encode_schema_change(version: u8, stream: i16, changes: &[SchemaChange]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&RESULT_SCHEMA_CHANGE.to_be_bytes());
    // The protocol carries a single change per result. Multi-object DDL emits
    // the first; drivers treat the rest as redundant notifications.
    let change = changes.first();
    match change {
        Some(change) => write_schema_change(&mut body, change),
        None => write_schema_change(
            &mut body,
            &SchemaChange {
                change: ChangeType::Updated,
                target: SchemaTarget::Keyspace,
                keyspace: String::new(),
                object: String::new(),
            },
        ),
    }
    encode_frame(response_version(version), stream, OP_RESULT, 0, &body)
}

/// Encode several schema changes as consecutive result frames, as Cassandra
/// does when one statement touches more than one object.
pub fn encode_schema_change_batch(
    version: u8,
    stream: i16,
    changes: &[SchemaChange],
) -> Vec<Vec<u8>> {
    changes
        .iter()
        .map(|change| {
            let mut body = Vec::new();
            body.extend_from_slice(&RESULT_SCHEMA_CHANGE.to_be_bytes());
            write_schema_change(&mut body, change);
            encode_frame(response_version(version), stream, OP_RESULT, 0, &body)
        })
        .collect()
}

fn write_schema_change(out: &mut Vec<u8>, change: &SchemaChange) {
    write_string(out, change.change.as_str());
    write_string(out, change.target.as_str());
    write_string(out, &change.keyspace);
    if !matches!(change.target, SchemaTarget::Keyspace) {
        write_string(out, &change.object);
    }
}

/// Encode an `ERROR` frame with the typed payload the code requires.
pub fn encode_error(version: u8, stream: i16, error: &CassandraError) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&error.code().to_be_bytes());
    write_string(&mut body, &error.to_string());
    match error {
        CassandraError::Unavailable {
            consistency,
            required,
            alive,
        } => {
            write_string(&mut body, consistency);
            body.extend_from_slice(&required.to_be_bytes());
            body.extend_from_slice(&alive.to_be_bytes());
        }
        CassandraError::WriteTimeout {
            consistency,
            received,
            block_for,
            write_type,
        } => {
            write_string(&mut body, consistency);
            body.extend_from_slice(&received.to_be_bytes());
            body.extend_from_slice(&block_for.to_be_bytes());
            // writeType: SIMPLE | BATCH | UNLOGGED_BATCH | COUNTER | BATCH_LOG | CAS | VIEW | CDC
            write_string(&mut body, write_type);
        }
        CassandraError::ReadTimeout {
            consistency,
            received,
            block_for,
            data_present,
        } => {
            write_string(&mut body, consistency);
            body.extend_from_slice(&received.to_be_bytes());
            body.extend_from_slice(&block_for.to_be_bytes());
            body.push(if *data_present { 1 } else { 0 });
        }
        CassandraError::Unprepared(id) => {
            crate::frame::write_short_bytes(&mut body, id);
        }
        _ => {}
    }
    encode_frame(response_version(version), stream, 0x00, 0, &body)
}

/// Encode an arbitrary execution result.
pub fn encode_result(
    version: u8,
    stream: i16,
    result: &ExecResult,
    skip_metadata: bool,
    metadata_changed: bool,
) -> Vec<Vec<u8>> {
    match result {
        ExecResult::Void => vec![encode_void(version, stream)],
        ExecResult::Rows(rows) => vec![encode_rows(
            version,
            stream,
            rows,
            skip_metadata,
            metadata_changed,
        )],
        ExecResult::SetKeyspace(name) => vec![encode_set_keyspace(version, stream, name)],
        ExecResult::SchemaChange(changes) => {
            if changes.is_empty() {
                vec![encode_void(version, stream)]
            } else {
                encode_schema_change_batch(version, stream, changes)
            }
        }
    }
}

/// Build a protocol `ERROR` for a `CassandraError`, guaranteeing the response
/// version bit is set once.
pub fn error_frame(version: u8, stream: i16, error: &CassandraError) -> Vec<u8> {
    encode_error(version, stream, error)
}

/// Translate a `Result` into either a result frame list or an error frame.
pub fn respond(
    version: u8,
    stream: i16,
    result: Result<ExecResult>,
    skip_metadata: bool,
    metadata_changed: bool,
) -> Vec<Vec<u8>> {
    match result {
        Ok(result) => encode_result(version, stream, &result, skip_metadata, metadata_changed),
        Err(error) => vec![encode_error(version, stream, &error)],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{HEADER_LEN, OP_RESULT, VERSION_V4, VERSION_V5, try_decode_frame};
    use bytes::BytesMut;

    fn spec(keyspace: &str, table: &str, name: &str, ty: CqlType) -> ColumnSpec {
        ColumnSpec::new(keyspace, table, name, ty)
    }

    /// Every variant `type_id` must be able to answer.
    fn every_cql_type() -> Vec<CqlType> {
        vec![
            CqlType::Ascii,
            CqlType::Bigint,
            CqlType::Blob,
            CqlType::Boolean,
            CqlType::Counter,
            CqlType::Date,
            CqlType::Decimal,
            CqlType::Double,
            CqlType::Duration,
            CqlType::Float,
            CqlType::Inet,
            CqlType::Int,
            CqlType::Smallint,
            CqlType::Text,
            CqlType::Time,
            CqlType::Timestamp,
            CqlType::Timeuuid,
            CqlType::Tinyint,
            CqlType::Uuid,
            CqlType::Varint,
            CqlType::List(Box::new(CqlType::Int)),
            CqlType::Set(Box::new(CqlType::Int)),
            CqlType::Map(Box::new(CqlType::Text), Box::new(CqlType::Int)),
            CqlType::Tuple(vec![CqlType::Int]),
            CqlType::Udt {
                keyspace: "ks".into(),
                name: "udt".into(),
                fields: vec![("f".into(), CqlType::Int)],
            },
            CqlType::Frozen(Box::new(CqlType::Int)),
        ]
    }

    #[test]
    fn type_ids_match_the_protocol_table() {
        assert_eq!(type_id(&CqlType::Ascii), 0x0001);
        assert_eq!(type_id(&CqlType::Int), 0x0009);
        assert_eq!(type_id(&CqlType::Timestamp), 0x000B);
        assert_eq!(type_id(&CqlType::Uuid), 0x000C);
        assert_eq!(type_id(&CqlType::Text), 0x000D);
        assert_eq!(type_id(&CqlType::Varint), 0x000E);
        assert_eq!(type_id(&CqlType::Timeuuid), 0x000F);
        assert_eq!(type_id(&CqlType::Inet), 0x0010);
        assert_eq!(type_id(&CqlType::Date), 0x0011);
        assert_eq!(type_id(&CqlType::Time), 0x0012);
        assert_eq!(type_id(&CqlType::Smallint), 0x0013);
        assert_eq!(type_id(&CqlType::Tinyint), 0x0014);
        assert_eq!(type_id(&CqlType::Duration), 0x0015);
        assert_eq!(type_id(&CqlType::List(Box::new(CqlType::Int))), 0x0020);
        assert_eq!(type_id(&CqlType::Map(Box::new(CqlType::Text), Box::new(CqlType::Int))), 0x0021);
        assert_eq!(type_id(&CqlType::Set(Box::new(CqlType::Int))), 0x0022);
        assert_eq!(type_id(&CqlType::Tuple(vec![CqlType::Int])), 0x0031);
        assert_eq!(type_id(&CqlType::Frozen(Box::new(CqlType::Text))), 0x000D);
    }

    /// `0x000A` is the legacy Java text alias, absent from the published wire
    /// table. Clients never send type ids, so the invariant is emit-side only
    /// (FR-CNP-045).
    #[test]
    fn no_type_maps_to_the_unassigned_0x000A() {
        for ty in every_cql_type() {
            assert_ne!(type_id(&ty), 0x000A, "{ty:?} must not emit 0x000A");
        }
    }

    /// `CqlType::protocol_id` (`crates/types/src/cql.rs`) is a second, public
    /// copy of the wire type table. It must agree with `type_id` here: a stale
    /// copy is exactly the misreading that made `Text` emit `0x000A`.
    #[test]
    fn protocol_id_matches_the_wire_table() {
        for ty in every_cql_type() {
            assert_eq!(ty.protocol_id(), Some(type_id(&ty)), "{ty:?}");
            assert_ne!(
                ty.protocol_id(),
                Some(0x000A),
                "{ty:?} must not use the unassigned 0x000A"
            );
        }
    }

    #[test]
    fn rows_frame_has_global_table_spec_and_values() {
        let columns = vec![
            spec("ks", "t", "id", CqlType::Int),
            spec("ks", "t", "v", CqlType::Text),
        ];
        let rows = RowSet {
            columns,
            rows: vec![vec![Some(1i32.to_be_bytes().to_vec()), Some(b"a".to_vec())]],
            paging_state: None,
        };
        let raw = encode_rows(VERSION_V4, 9, &rows, false, false);
        assert_eq!(raw[4], OP_RESULT);
        let mut buf = BytesMut::from(raw.as_slice());
        let frame = try_decode_frame(&mut buf).unwrap().unwrap();
        assert_eq!(frame.stream, 9);
        let body = frame.body;
        assert_eq!(i32::from_be_bytes([body[0], body[1], body[2], body[3]]), RESULT_ROWS);
        let flags = i32::from_be_bytes([body[4], body[5], body[6], body[7]]);
        assert_eq!(flags & META_GLOBAL_TABLES_SPEC, META_GLOBAL_TABLES_SPEC);
        assert_eq!(flags & META_NO_METADATA, 0);
        assert_eq!(i32::from_be_bytes([body[8], body[9], body[10], body[11]]), 2);
    }

    #[test]
    fn paged_rows_set_has_more_pages_and_state() {
        let rows = RowSet {
            columns: vec![spec("ks", "t", "id", CqlType::Int)],
            rows: vec![],
            paging_state: Some(vec![0xde, 0xad]),
        };
        let raw = encode_rows(VERSION_V4, 1, &rows, false, false);
        let mut buf = BytesMut::from(raw.as_slice());
        let frame = try_decode_frame(&mut buf).unwrap().unwrap();
        let body = frame.body;
        let flags = i32::from_be_bytes([body[4], body[5], body[6], body[7]]);
        assert_eq!(flags & META_HAS_MORE_PAGES, META_HAS_MORE_PAGES);
    }

    #[test]
    fn skip_metadata_suppresses_column_specs() {
        let rows = RowSet {
            columns: vec![spec("ks", "t", "id", CqlType::Int)],
            rows: vec![vec![Some(vec![0, 0, 0, 1])]],
            paging_state: None,
        };
        let raw = encode_rows(VERSION_V4, 1, &rows, true, false);
        let mut buf = BytesMut::from(raw.as_slice());
        let frame = try_decode_frame(&mut buf).unwrap().unwrap();
        let body = frame.body;
        let flags = i32::from_be_bytes([body[4], body[5], body[6], body[7]]);
        assert_eq!(flags & META_NO_METADATA, META_NO_METADATA);
        // 4 kind + 4 flags + 4 column count + 4 row count + 4 value length + 4 value
        assert_eq!(body.len(), 4 + 4 + 4 + 4 + 4 + 4);
    }

    #[test]
    fn decode_execute_v5_reads_metadata_id_and_flags() {
        let mut body = Vec::new();
        crate::frame::write_short_bytes(&mut body, &[9, 9]);
        write_bytes(&mut body, &[1, 2, 3]);
        body.extend_from_slice(&0x0001u16.to_be_bytes()); // consistency ONE
        body.extend_from_slice(&(QF_VALUES | QF_SKIP_METADATA).to_be_bytes());
        body.extend_from_slice(&1u16.to_be_bytes());
        write_bytes(&mut body, &7i32.to_be_bytes());
        let (id, metadata_id, options) = decode_execute(5, &body, 0).unwrap();
        assert_eq!(id, vec![9, 9]);
        assert_eq!(metadata_id, Some(vec![1, 2, 3]));
        assert!(options.skip_metadata, "SKIP_METADATA must be decoded");
        assert_eq!(options.values.len(), 1);
    }

    #[test]
    fn register_normalises_and_rejects_unknown_event_types() {
        let mut body = Vec::new();
        crate::frame::write_string_list(&mut body, &["schema_change", "STATUS_CHANGE"]);
        assert_eq!(
            decode_register(&body).unwrap(),
            vec!["SCHEMA_CHANGE".to_string(), "STATUS_CHANGE".to_string()]
        );

        let mut body = Vec::new();
        crate::frame::write_string_list(&mut body, &["NOT_AN_EVENT"]);
        let err = decode_register(&body).unwrap_err();
        assert!(err.to_string().contains("NOT_AN_EVENT"), "{err}");
    }

    #[test]
    fn decode_query_values_and_paging() {
        let mut body = Vec::new();
        crate::frame::write_long_string(&mut body, "SELECT * FROM t WHERE id = ?");
        body.extend_from_slice(&0x0001u16.to_be_bytes()); // ONE
        body.push((QF_VALUES | QF_PAGE_SIZE | QF_SKIP_METADATA) as u8);
        body.extend_from_slice(&1u16.to_be_bytes());
        write_bytes(&mut body, &7i32.to_be_bytes());
        body.extend_from_slice(&128i32.to_be_bytes());
        let (query, options) = decode_query(VERSION_V4, &body, 0).unwrap();
        assert_eq!(query, "SELECT * FROM t WHERE id = ?");
        assert_eq!(options.consistency, Some(Consistency::One));
        assert_eq!(options.values.len(), 1);
        assert_eq!(options.page_size, Some(128));
        assert!(options.skip_metadata);
    }

    #[test]
    fn page_size_bytes_without_page_size_is_not_byte_paging() {
        // `0x400` adds no field of its own: without `0x04` it must be ignored,
        // leave paging disabled and consume no size from the body.
        let mut body = Vec::new();
        crate::frame::write_long_string(&mut body, "SELECT * FROM t");
        body.extend_from_slice(&0x0001u16.to_be_bytes()); // ONE
        body.extend_from_slice(&QF_PAGE_SIZE_BYTES.to_be_bytes());
        let (_, options) = decode_query(VERSION_V5, &body, 0).unwrap();
        assert_eq!(options.page_size, None);
        assert_eq!(options.page_size_bytes, None);
        assert_eq!(options.paging_state, None);

        // With both flags, the single decoded size becomes a byte budget.
        let mut body = Vec::new();
        crate::frame::write_long_string(&mut body, "SELECT * FROM t");
        body.extend_from_slice(&0x0001u16.to_be_bytes());
        body.extend_from_slice(&(QF_PAGE_SIZE | QF_PAGE_SIZE_BYTES).to_be_bytes());
        body.extend_from_slice(&10i32.to_be_bytes());
        let (_, options) = decode_query(VERSION_V5, &body, 0).unwrap();
        assert_eq!(options.page_size, None);
        assert_eq!(options.page_size_bytes, Some(10));
    }

    #[test]
    fn decode_execute_reads_id_then_options() {
        let mut body = Vec::new();
        crate::frame::write_short_bytes(&mut body, &[1, 2, 3, 4]);
        body.extend_from_slice(&0x0004u16.to_be_bytes()); // QUORUM
        body.push(0);
        let (id, metadata_id, options) = decode_execute(VERSION_V4, &body, 0).unwrap();
        assert_eq!(id, vec![1, 2, 3, 4]);
        assert!(metadata_id.is_none(), "v4 has no result metadata id");
        assert_eq!(options.consistency, Some(Consistency::Quorum));
    }

    #[test]
    fn decode_batch_text_and_prepared() {
        let mut body = Vec::new();
        body.push(BATCH_LOGGED);
        body.extend_from_slice(&2u16.to_be_bytes());
        body.push(0);
        crate::frame::write_long_string(&mut body, "INSERT INTO t (id) VALUES (?)");
        body.extend_from_slice(&1u16.to_be_bytes());
        write_bytes(&mut body, &1i32.to_be_bytes());
        body.push(1);
        crate::frame::write_short_bytes(&mut body, &[9, 9]);
        body.extend_from_slice(&0u16.to_be_bytes());
        body.extend_from_slice(&0x0001u16.to_be_bytes());
        body.push(0);
        let (kind, statements, options) = decode_batch(VERSION_V4, &body, 0).unwrap();
        assert_eq!(kind, BatchKind::Logged);
        assert_eq!(statements.len(), 2);
        assert_eq!(options.consistency, Some(Consistency::One));
    }

    #[test]
    fn unavailable_error_carries_typed_payload() {
        let error = CassandraError::Unavailable {
            consistency: "QUORUM".into(),
            required: 2,
            alive: 1,
        };
        let raw = encode_error(VERSION_V4, 3, &error);
        let mut buf = BytesMut::from(raw.as_slice());
        let frame = try_decode_frame(&mut buf).unwrap().unwrap();
        assert_eq!(frame.opcode, 0x00);
        let code = i32::from_be_bytes([
            frame.body[0],
            frame.body[1],
            frame.body[2],
            frame.body[3],
        ]);
        assert_eq!(code, crate::error::codes::UNAVAILABLE);
        // message + consistency + required + alive follow the code.
        assert!(frame.body.len() > 4 + 2 + 4);
    }

    #[test]
    fn schema_change_frame_encodes_target_payload() {
        let change = SchemaChange {
            change: ChangeType::Created,
            target: SchemaTarget::Table,
            keyspace: "ks".into(),
            object: "t".into(),
        };
        let raw = encode_schema_change(VERSION_V4, 1, &[change]);
        let mut buf = BytesMut::from(raw.as_slice());
        let frame = try_decode_frame(&mut buf).unwrap().unwrap();
        assert_eq!(
            i32::from_be_bytes([
                frame.body[0],
                frame.body[1],
                frame.body[2],
                frame.body[3]
            ]),
            RESULT_SCHEMA_CHANGE
        );
        assert_eq!(frame.body[4], 0);
        assert_eq!(frame.body[5], 7); // "CREATED"
    }

    #[test]
    fn header_is_nine_bytes() {
        assert_eq!(HEADER_LEN, 9);
    }
}
