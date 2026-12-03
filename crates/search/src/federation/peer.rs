//! The SpaceStorage peer transport (`T200`; `FR-OS-1505`, `FR-OS-1802`).
//!
//! A remote configured with `tcp://host:port` (or a bare `host:port`) is a
//! SpaceStorage peer. The client authenticates with the cluster join secret and
//! sends one `MSG_SEARCH_QUERY` frame; the server answers with the same
//! [`crate::query`] executor the local surface uses. Nothing here invents a
//! result: a failed dial, a refused secret or an engine error is returned as a
//! refusal, so a cross-cluster search never returns a partial page.

use serde_json::{json, Value};
use spacestorage_internode::frame::{decode_frame, encode_frame, Frame, FrameError};
use spacestorage_internode::registry;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{timeout, Duration};

use crate::error::SearchError;
use crate::index::IndexEngine;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// One request to the first reachable peer seed.
pub async fn query(
    seeds: &[String],
    secret: &[u8],
    payload: &[u8],
) -> Result<Value, SearchError> {
    let mut last = None;
    for seed in seeds {
        match query_seed(seed, secret, payload).await {
            Ok(value) => return Ok(value),
            Err(error) => last = Some(error),
        }
    }
    Err(last.unwrap_or_else(|| peer_refusal("no peer seed is configured")))
}

fn peer_refusal(detail: impl Into<String>) -> SearchError {
    SearchError::IllegalArgument {
        reason: format!("[peer_unavailable] {}", detail.into()),
    }
}

async fn query_seed(seed: &str, secret: &[u8], payload: &[u8]) -> Result<Value, SearchError> {
    let dial = spacestorage_internode::tcp_dial_addr(seed)
        .ok_or_else(|| peer_refusal(format!("seed [{seed}] is not a tcp address")))?;
    let mut stream = timeout(CONNECT_TIMEOUT, TcpStream::connect(&dial))
        .await
        .map_err(|_| peer_refusal(format!("connect to [{dial}] timed out")))?
        .map_err(|error| peer_refusal(format!("connect to [{dial}] failed: {error}")))?;

    write_frame(&mut stream, 0, secret).await?;
    let auth = read_frame(&mut stream).await?;
    if auth.msg_type != registry::MSG_ACK {
        return Err(peer_refusal(format!(
            "peer answered auth with message {}",
            auth.msg_type
        )));
    }
    if !auth.payload.eq_ignore_ascii_case(br#"{"ok":true}"#) {
        return Err(peer_refusal("peer refused the cluster join secret"));
    }

    write_frame(&mut stream, registry::MSG_SEARCH_QUERY, payload).await?;
    let reply = read_frame(&mut stream).await?;
    if reply.msg_type != registry::MSG_ACK {
        return Err(peer_refusal(format!(
            "peer answered the search with message {}",
            reply.msg_type
        )));
    }
    let value: Value = serde_json::from_slice(&reply.payload).map_err(|error| {
        peer_refusal(format!("peer reply is not JSON: {error}"))
    })?;
    if value.get("ok").and_then(Value::as_bool) != Some(true) {
        let reason = value
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("peer search failed");
        return Err(peer_refusal(reason));
    }
    Ok(value.get("response").cloned().unwrap_or(Value::Null))
}

async fn write_frame(stream: &mut TcpStream, msg_type: u16, payload: &[u8]) -> Result<(), SearchError> {
    let encoded = encode_frame(msg_type, payload);
    timeout(IO_TIMEOUT, stream.write_all(&encoded))
        .await
        .map_err(|_| peer_refusal("peer write timed out"))?
        .map_err(|error| peer_refusal(format!("peer write failed: {error}")))
}

async fn read_frame(stream: &mut TcpStream) -> Result<Frame, SearchError> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let deadline = tokio::time::Instant::now() + IO_TIMEOUT;
    loop {
        if tokio::time::Instant::now() > deadline {
            return Err(peer_refusal("peer reply timed out"));
        }
        match decode_frame(&buf) {
            Ok((frame, consumed)) => {
                buf.drain(..consumed);
                return Ok(frame);
            }
            Err(FrameError::Truncated) => {}
            Err(error) => return Err(peer_refusal(format!("peer frame: {error}"))),
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let read = timeout(remaining, stream.read(&mut chunk))
            .await
            .map_err(|_| peer_refusal("peer read timed out"))?
            .map_err(|error| peer_refusal(format!("peer read failed: {error}")))?;
        if read == 0 {
            return Err(peer_refusal("peer closed the connection"));
        }
        buf.extend_from_slice(&chunk[..read]);
        if buf.len() > 1 << 24 {
            return Err(peer_refusal("peer frame is too large"));
        }
    }
}

/// Answer one inbound `MSG_SEARCH_QUERY` frame on the node's internode port.
///
/// The payload is `{"op":"search"|"transform_page", …}`; the reply is
/// `{"ok":true,"response":…}` or `{"ok":false,"error":…}`.
pub async fn answer(engine: &IndexEngine, payload: &[u8]) -> Vec<u8> {
    match answer_inner(engine, payload).await {
        Ok(response) => json!({"ok": true, "response": response}),
        Err(error) => json!({"ok": false, "error": error.to_string()}),
    }
    .to_string()
    .into_bytes()
}

async fn answer_inner(engine: &IndexEngine, payload: &[u8]) -> Result<Value, SearchError> {
    let value: Value = serde_json::from_slice(payload).map_err(|error| SearchError::IllegalArgument {
        reason: format!("[peer_payload] is not JSON: {error}"),
    })?;
    let op = value.get("op").and_then(Value::as_str).unwrap_or("search");
    let index = value
        .get("index")
        .and_then(Value::as_str)
        .ok_or_else(|| SearchError::IllegalArgument {
            reason: "[peer_payload] has no [index]".into(),
        })?;
    match op {
        "search" => {
            let body = value.get("body").cloned().unwrap_or(Value::Null);
            let request = crate::query::parse_search_request("", &body)?;
            let response = engine.search_with_knn(index, &request).await?;
            Ok(response.to_json())
        }
        "transform_page" => {
            let query = match value.get("query") {
                Some(query) if !query.is_null() => Some(crate::query::QueryNode::from_json(
                    "/peer/query",
                    query,
                )?),
                _ => None,
            };
            let after = value.get("after").and_then(Value::as_u64);
            let size = value
                .get("size")
                .and_then(Value::as_u64)
                .unwrap_or(u64::from(crate::transform::DEFAULT_BATCH_SIZE))
                .min(u64::from(u32::MAX)) as u32;
            engine.transform_page(index, query.as_ref(), after, size)
        }
        other => Err(SearchError::IllegalArgument {
            reason: format!("[peer_op] [{other}] is not search|transform_page"),
        }),
    }
}
