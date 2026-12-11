//! Protocol mismatch refusal payloads (data-model §8).

use crate::signature::ProtocolFamily;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ProtocolCoreError {
    #[error("{0}")]
    Message(String),
}

/// Bytes to send before closing on signature mismatch (FR-004).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MismatchRefusal {
    pub body: Vec<u8>,
}

impl MismatchRefusal {
    pub fn for_family(family: ProtocolFamily) -> Self {
        let body = match family {
            ProtocolFamily::Postgresql => {
                // ErrorResponse 08P01 — minimal; handlers may replace with full encoder.
                b"E".to_vec() // placeholder marker; PG handler writes full ErrorResponse
            }
            ProtocolFamily::Redis => b"-ERR unknown protocol\r\n".to_vec(),
            ProtocolFamily::Cassandra => {
                // ERROR PROTOCOL_ERROR (0x000A) — handlers encode full frame.
                b"PROTOCOL_ERROR".to_vec()
            }
            ProtocolFamily::ClickHouseNative => {
                b"Code: 101. UNEXPECTED_PACKET_FROM_CLIENT\n".to_vec()
            }
            ProtocolFamily::Elasticsearch
            | ProtocolFamily::S3
            | ProtocolFamily::WebDav
            | ProtocolFamily::ClickHouseHttp
            | ProtocolFamily::Prometheus => {
                b"HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain\r\nContent-Length: 17\r\nConnection: close\r\n\r\nprotocol mismatch"
                    .to_vec()
            }
            // The peer sees this protocol's own bytes: one OP_MSG whose body is
            // `{ok: 0, errmsg: "protocol_mismatch", code: 17,
            // codeName: "ProtocolError"}` (`contracts/wire.md`, `026` T014).
            ProtocolFamily::MongoDb => mongo_mismatch_op_msg(),
        };
        Self { body }
    }
}

/// OP_MSG mismatch document, encoded without a BSON dependency so the signature
/// layer stays a leaf crate.
fn mongo_mismatch_op_msg() -> Vec<u8> {
    let mut doc = Vec::new();
    // int32 ok: 0.0
    doc.push(0x01);
    doc.extend_from_slice(b"ok\0");
    doc.extend_from_slice(&0.0f64.to_le_bytes());
    // string errmsg
    doc.push(0x02);
    doc.extend_from_slice(b"errmsg\0");
    push_string(&mut doc, "protocol_mismatch");
    // int32 code: 17
    doc.push(0x10);
    doc.extend_from_slice(b"code\0");
    doc.extend_from_slice(&17i32.to_le_bytes());
    // string codeName
    doc.push(0x02);
    doc.extend_from_slice(b"codeName\0");
    push_string(&mut doc, "ProtocolError");
    doc.push(0);

    let mut with_len = Vec::with_capacity(doc.len() + 4);
    with_len.extend_from_slice(&((doc.len() + 4) as i32).to_le_bytes());
    with_len.extend_from_slice(&doc);

    let mut frame = Vec::new();
    let total = 16 + 4 + 1 + with_len.len();
    frame.extend_from_slice(&(total as i32).to_le_bytes());
    frame.extend_from_slice(&0i32.to_le_bytes()); // requestID
    frame.extend_from_slice(&0i32.to_le_bytes()); // responseTo
    frame.extend_from_slice(&2013i32.to_le_bytes()); // OP_MSG
    frame.extend_from_slice(&0u32.to_le_bytes()); // flagBits
    frame.push(0); // kind-0 body
    frame.extend_from_slice(&with_len);
    frame
}

fn push_string(out: &mut Vec<u8>, value: &str) {
    let len = value.len() as i32 + 1;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(value.as_bytes());
    out.push(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mongodb_mismatch_is_one_op_msg_document() {
        let body = MismatchRefusal::for_family(ProtocolFamily::MongoDb).body;
        assert!(body.len() > 20);
        let len = i32::from_le_bytes(body[..4].try_into().unwrap()) as usize;
        assert_eq!(len, body.len());
        let op = i32::from_le_bytes(body[12..16].try_into().unwrap());
        assert_eq!(op, 2013);
        assert_eq!(body[20], 0, "kind-0 body section");
        assert!(
            body.windows(b"protocol_mismatch".len())
                .any(|w| w == b"protocol_mismatch")
        );
        assert!(body.windows(10).any(|w| w == b"ProtocolEr"));
    }
}
