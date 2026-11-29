//! Live Prometheus entrypoint harness (`021` T093–T098; FR-070/FR-110).
//!
//! The handler is served over a real loopback TCP socket and every request is a
//! real HTTP/1.1 exchange. Remote write/read bodies are produced by the in-house
//! `prompb` codec and compressed by the crate's own snappy block owner, so the
//! conformance client exercises the documented wire format rather than a helper
//! the handler also uses. No mock surface is involved.
//!
//! Connections are served **sequentially** by the accept loop: each client sends
//! `Connection: close`, so awaiting [`PromEndpoint::stop`] also drops the handler
//! and its engine handles, which is what a restart test needs.

#![cfg(feature = "complete-product")]

use std::net::SocketAddr;
use std::sync::Arc;

use bytes::Bytes;
use spacestorage_codec::codec::snappy;
use spacestorage_handler_prometheus::handler::PrometheusHandler;
use spacestorage_timeseries::prompb::read::{ReadRequest, ReadResponse};
use spacestorage_timeseries::prompb::wire::Message;
use spacestorage_timeseries::prompb::write::WriteRequest;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

/// One decoded HTTP reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpReply {
    pub status: u16,
    /// Lower-cased header names.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpReply {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|error| panic!("reply is not JSON ({error}): {:?}", self.body))
    }

    fn parse(raw: &[u8]) -> Self {
        let split = raw
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .unwrap_or_else(|| panic!("reply has no header terminator: {:?}", raw));
        let head = String::from_utf8_lossy(&raw[..split]).to_string();
        let body = raw[split + 4..].to_vec();
        let mut lines = head.split("\r\n");
        let status_line = lines.next().expect("status line");
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|text| text.parse().ok())
            .unwrap_or_else(|| panic!("malformed status line: {status_line:?}"));
        let headers = lines
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
            .collect();
        Self {
            status,
            headers,
            body,
        }
    }
}

/// A live Prometheus entrypoint bound to one ephemeral loopback port.
pub struct PromEndpoint {
    addr: SocketAddr,
    cancel: CancellationToken,
    join: tokio::task::JoinHandle<()>,
}

impl PromEndpoint {
    /// Serve `handler` on `127.0.0.1:0`.
    pub async fn boot(handler: Arc<PrometheusHandler>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let join = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = token.cancelled() => break,
                    accepted = listener.accept() => {
                        let (stream, _) = match accepted {
                            Ok(accepted) => accepted,
                            Err(_) => break,
                        };
                        handler.serve(stream, token.clone()).await;
                    }
                }
            }
        });
        Self { addr, cancel, join }
    }

    /// One HTTP/1.1 request/response round trip.
    pub async fn request(
        &self,
        method: &str,
        target: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> HttpReply {
        let mut stream = TcpStream::connect(self.addr).await.expect("connect");
        let mut head = format!(
            "{method} {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nContent-Length: {}\r\n",
            body.len()
        );
        for (name, value) in headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");
        stream
            .write_all(head.as_bytes())
            .await
            .expect("write request head");
        if !body.is_empty() {
            stream.write_all(body).await.expect("write request body");
        }
        stream.flush().await.expect("flush request");
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.expect("read reply");
        HttpReply::parse(&raw)
    }

    /// Cancel the entrypoint and wait for the handler (and its engines) to drop.
    pub async fn stop(self) {
        self.cancel.cancel();
        let _ = self.join.await;
    }
}

/// A remote-write body: `WriteRequest` encoded in-house, snappy block.
pub fn encode_write(request: &WriteRequest) -> Vec<u8> {
    snappy::compress(&request.encode_to_bytes())
}

/// A remote-read request body: `ReadRequest` encoded in-house, snappy block.
pub fn encode_read(request: &ReadRequest) -> Vec<u8> {
    snappy::compress(&request.encode_to_bytes())
}

/// Decode a snappy remote-read response.
pub fn decode_read_reply(body: &[u8]) -> ReadResponse {
    let decoded = snappy::decompress_block(body).expect("snappy read response");
    ReadResponse::from_bytes(&Bytes::from(decoded)).expect("prompb ReadResponse")
}

/// Percent-encode one query-string value (RFC 3986 unreserved characters stay).
pub fn encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            b' ' => out.push_str("%20"),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}
