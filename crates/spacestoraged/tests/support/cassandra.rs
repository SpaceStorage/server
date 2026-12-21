//! Minimal CQL native v4 client for multi-process commit tests (`demo`/`demo`).

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use bytes::BytesMut;
use spacestorage_handler_cassandra::frame::{
    OP_AUTH_RESPONSE, OP_AUTHENTICATE, OP_AUTH_SUCCESS, OP_ERROR, OP_OPTIONS, OP_QUERY, OP_READY,
    OP_RESULT, OP_STARTUP, OP_SUPPORTED, RESULT_ROWS, RESULT_VOID, VERSION_V4, encode_frame,
    try_decode_frame,
    write_bytes, write_long_string, write_string_map,
};

pub struct CqlClient {
    stream: TcpStream,
    buf: BytesMut,
    stream_id: i16,
}

impl CqlClient {
    pub fn connect(addr: SocketAddr) -> Result<Self, String> {
        let mut last = String::new();
        for _ in 0..30 {
            match TcpStream::connect_timeout(&addr, Duration::from_secs(5)) {
                Ok(stream) => {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(30)))
                        .ok();
                    stream
                        .set_write_timeout(Some(Duration::from_secs(5)))
                        .ok();
                    let mut client = Self {
                        stream,
                        buf: BytesMut::new(),
                        stream_id: 0,
                    };
                    client.handshake()?;
                    return Ok(client);
                }
                Err(error) => last = error.to_string(),
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Err(format!("cassandra connect {addr}: {last}"))
    }

    fn handshake(&mut self) -> Result<(), String> {
        self.send_frame(OP_OPTIONS, &[])?;
        let frame = self.recv_frame()?;
        if frame.opcode != OP_SUPPORTED {
            return Err(format!("expected SUPPORTED, got opcode {}", frame.opcode));
        }
        let mut body = Vec::new();
        write_string_map(&mut body, &[("CQL_VERSION", "3.4.6")]);
        self.send_frame(OP_STARTUP, &body)?;
        loop {
            let frame = self.recv_frame()?;
            match frame.opcode {
                OP_READY => return Ok(()),
                OP_AUTHENTICATE => {
                    let mut token = vec![0u8];
                    token.extend_from_slice(b"demo");
                    token.push(0);
                    token.extend_from_slice(b"demo");
                    let mut auth = Vec::new();
                    write_bytes(&mut auth, &token);
                    self.send_frame(OP_AUTH_RESPONSE, &auth)?;
                }
                OP_AUTH_SUCCESS => {
                    let ready = self.recv_frame()?;
                    if ready.opcode != OP_READY {
                        return Err(format!(
                            "expected READY after AUTH_SUCCESS, got {}",
                            ready.opcode
                        ));
                    }
                    return Ok(());
                }
                OP_ERROR => return Err(decode_error(&frame.body)),
                other => return Err(format!("unexpected opcode during auth: {other}")),
            }
        }
    }

    pub fn query(&mut self, cql: &str, consistency: u16) -> Result<CqlResult, String> {
        let mut body = Vec::new();
        write_long_string(&mut body, cql);
        body.extend_from_slice(&consistency.to_be_bytes());
        body.push(0); // no query flags
        self.send_frame(OP_QUERY, &body)?;
        let frame = self.recv_frame()?;
        match frame.opcode {
            OP_RESULT => Ok(decode_result(&frame.body)?),
            OP_ERROR => Err(decode_error(&frame.body)),
            other => Err(format!("unexpected opcode {other}")),
        }
    }
}

pub struct CqlResult {
    pub kind: &'static str,
    pub rows: Vec<Vec<Option<String>>>,
}

fn decode_result(body: &[u8]) -> Result<CqlResult, String> {
    if body.len() < 4 {
        return Err("short RESULT body".into());
    }
    let kind = i32::from_be_bytes(body[0..4].try_into().unwrap());
    match kind {
        RESULT_VOID | 5 => Ok(CqlResult {
            kind: "void",
            rows: Vec::new(),
        }),
        RESULT_ROWS => {
            let rows = decode_rows_body(body)?;
            let string_rows = rows
                .rows
                .into_iter()
                .map(|row| {
                    row.into_iter()
                        .map(|cell| {
                            cell.map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                        })
                        .collect()
                })
                .collect();
            Ok(CqlResult {
                kind: "rows",
                rows: string_rows,
            })
        }
        other => Err(format!("unexpected RESULT kind {other}")),
    }
}

fn decode_rows_body(body: &[u8]) -> Result<Rows, String> {
    let kind = i32::from_be_bytes(body[0..4].try_into().map_err(|_| "short kind")?);
    if kind != RESULT_ROWS {
        return Err(format!("expected ROWS result, got {kind}"));
    }
    let mut offset = 4;
    let flags = read_i32_at(body, &mut offset)?;
    let count = read_i32_at(body, &mut offset)? as usize;
    let global = flags & 0x0001 != 0;
    let paged = flags & 0x0002 != 0;
    let no_metadata = flags & 0x0004 != 0;
    let metadata_changed = flags & 0x0008 != 0;
    let mut paging_state = None;
    if paged {
        paging_state = read_bytes_at(body, &mut offset);
    }
    if metadata_changed {
        let n = u16::from_be_bytes([body[offset], body[offset + 1]]) as usize;
        offset += 2 + n;
    }
    let mut columns = Vec::new();
    let mut types = Vec::new();
    if !no_metadata {
        if global {
            let _ = read_string(body, &mut offset)?;
            let _ = read_string(body, &mut offset)?;
        }
        for _ in 0..count {
            if !global {
                let _ = read_string(body, &mut offset)?;
                let _ = read_string(body, &mut offset)?;
            }
            columns.push(read_string(body, &mut offset)?);
            types.push(read_i16_at(body, &mut offset)?);
        }
    }
    let row_count = read_i32_at(body, &mut offset)? as usize;
    let mut rows = Vec::with_capacity(row_count);
    for _ in 0..row_count {
        let mut row = Vec::with_capacity(count);
        for _ in 0..count {
            row.push(read_bytes_at(body, &mut offset));
        }
        rows.push(row);
    }
    Ok(Rows {
        columns,
        types,
        rows,
        paging_state,
    })
}

struct Rows {
    columns: Vec<String>,
    types: Vec<i16>,
    rows: Vec<Vec<Option<Vec<u8>>>>,
    paging_state: Option<Vec<u8>>,
}

fn read_i32_at(body: &[u8], offset: &mut usize) -> Result<i32, String> {
    if *offset + 4 > body.len() {
        return Err("truncated int".into());
    }
    let value = i32::from_be_bytes(body[*offset..*offset + 4].try_into().unwrap());
    *offset += 4;
    Ok(value)
}

fn read_i16_at(body: &[u8], offset: &mut usize) -> Result<i16, String> {
    if *offset + 2 > body.len() {
        return Err("truncated short".into());
    }
    let value = i16::from_be_bytes(body[*offset..*offset + 2].try_into().unwrap());
    *offset += 2;
    Ok(value)
}

fn read_string(body: &[u8], offset: &mut usize) -> Result<String, String> {
    if *offset + 2 > body.len() {
        return Err("truncated string".into());
    }
    let n = u16::from_be_bytes(body[*offset..*offset + 2].try_into().unwrap()) as usize;
    *offset += 2;
    if *offset + n > body.len() {
        return Err("truncated string body".into());
    }
    let s = String::from_utf8(body[*offset..*offset + n].to_vec()).map_err(|e| e.to_string())?;
    *offset += n;
    Ok(s)
}

fn read_bytes_at(body: &[u8], offset: &mut usize) -> Option<Vec<u8>> {
    if *offset + 4 > body.len() {
        return None;
    }
    let n = i32::from_be_bytes(body[*offset..*offset + 4].try_into().ok()?);
    *offset += 4;
    if n < 0 {
        return None;
    }
    let n = n as usize;
    if *offset + n > body.len() {
        return None;
    }
    let out = body[*offset..*offset + n].to_vec();
    *offset += n;
    Some(out)
}

fn decode_error(body: &[u8]) -> String {
    if body.len() < 8 {
        return "cql error (short body)".into();
    }
    let code = i32::from_be_bytes(body[0..4].try_into().unwrap());
    let mut offset = 4;
    let message = read_string(body, &mut offset).unwrap_or_default();
    format!("cql error {code}: {message}")
}

struct Frame {
    opcode: u8,
    body: Vec<u8>,
}

impl CqlClient {
    fn send_frame(&mut self, opcode: u8, body: &[u8]) -> Result<(), String> {
        let stream = self.stream_id;
        self.stream_id = self.stream_id.wrapping_add(1);
        let bytes = encode_frame(VERSION_V4, stream, opcode, 0, body);
        self.stream
            .write_all(&bytes)
            .map_err(|error| error.to_string())
    }

    fn recv_frame(&mut self) -> Result<Frame, String> {
        loop {
            if let Ok(Some(frame)) = try_decode_frame(&mut self.buf) {
                return Ok(Frame {
                    opcode: frame.opcode,
                    body: frame.body.to_vec(),
                });
            }
            let mut chunk = [0u8; 8192];
            let read = self
                .stream
                .read(&mut chunk)
                .map_err(|error| error.to_string())?;
            if read == 0 {
                return Err("cassandra connection closed".into());
            }
            self.buf.extend_from_slice(&chunk[..read]);
        }
    }
}

/// Consistency levels used in the matrix (`QUORUM` write + read).
pub const CONSISTENCY_QUORUM: u16 = 0x0004;
pub const CONSISTENCY_ONE: u16 = 0x0001;