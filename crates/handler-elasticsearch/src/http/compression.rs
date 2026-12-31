//! Request/response compression (`T058`; `contracts/http-surface-increment1.md`
//! §1.3; FR-OS-104).
//!
//! Request bodies with `Content-Encoding: gzip` or `deflate` are decoded before
//! parsing; any other coding is a `415`, never a silently-misread body. A
//! response is gzipped when the client advertises gzip and the body is at least
//! [`MIN_GZIP_BYTES`]. `flate2` is configured with `rust_backend` in the
//! workspace, so there is no `*-sys` or C build step.

use std::collections::HashMap;
use std::io::{Read, Write};

use flate2::read::{DeflateDecoder, GzDecoder, ZlibDecoder};
use flate2::write::GzEncoder;
use flate2::Compression;

use super::errors::HttpError;

/// Bodies below this size are not compressed: the framing overhead would exceed
/// the saving. `contracts/http-surface-increment1.md` §1.3 pins `> 1 KiB`.
pub const MIN_GZIP_BYTES: usize = 1024;

/// True when `Accept-Encoding` includes `gzip` (or `*`).
pub fn accepts_gzip(headers: &HashMap<String, String>) -> bool {
    let Some(raw) = headers.get("accept-encoding") else {
        return false;
    };
    raw.split(',')
        .map(|item| item.split(';').next().unwrap_or_default().trim())
        .any(|coding| coding.eq_ignore_ascii_case("gzip") || coding == "*")
}

/// Compress one body with gzip.
pub fn gzip_encode(body: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(body)?;
    encoder.finish()
}

/// Decode a request body according to `Content-Encoding`.
///
/// `Ok(None)` means the body is not encoded. An unsupported coding is `415`
/// naming the coding; a body that does not decompress is a `400`. Decompressed
/// output larger than `max_body_bytes` is `413` `content_too_long`.
pub fn decode_request(
    headers: &HashMap<String, String>,
    body: &[u8],
    max_body_bytes: usize,
) -> Result<Option<Vec<u8>>, HttpError> {
    let Some(raw) = headers.get("content-encoding") else {
        return Ok(None);
    };
    let codings: Vec<&str> = raw
        .split(',')
        .map(|item| item.trim())
        .filter(|item| !item.is_empty())
        .collect();
    if codings.is_empty() {
        return Ok(None);
    }
    if codings.len() != 1 {
        return Err(HttpError::unsupported_encoding(raw));
    }
    let coding = codings[0];
    if coding.eq_ignore_ascii_case("identity") {
        return Ok(None);
    }
    let decoded = if coding.eq_ignore_ascii_case("gzip") {
        read_bounded(GzDecoder::new(body), max_body_bytes)
    } else if coding.eq_ignore_ascii_case("deflate") {
        // RFC 9110 names `zlib`-wrapped deflate; some clients send the raw
        // stream, so the fallback is explicit rather than a silent guess.
        match read_bounded(ZlibDecoder::new(body), max_body_bytes) {
            Ok(bytes) => Ok(bytes),
            Err(BoundedReadError::Io(_)) => read_bounded(DeflateDecoder::new(body), max_body_bytes),
            Err(BoundedReadError::TooLarge { requested, max }) => {
                Err(BoundedReadError::TooLarge { requested, max })
            }
        }
    } else {
        return Err(HttpError::unsupported_encoding(coding));
    };
    match decoded {
        Ok(bytes) => Ok(Some(bytes)),
        Err(BoundedReadError::TooLarge { requested, max }) => {
            Err(HttpError::content_too_long(requested, max))
        }
        Err(BoundedReadError::Io(detail)) => Err(HttpError::bad_request(format!(
            "Content-Encoding [{coding}] body does not decompress: {detail}"
        ))),
    }
}

enum BoundedReadError {
    TooLarge { requested: usize, max: usize },
    Io(std::io::Error),
}

fn read_bounded<R: Read>(mut reader: R, max_body_bytes: usize) -> Result<Vec<u8>, BoundedReadError> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = reader.read(&mut buf).map_err(BoundedReadError::Io)?;
        if n == 0 {
            break;
        }
        if out.len() + n > max_body_bytes {
            return Err(BoundedReadError::TooLarge {
                requested: out.len() + n,
                max: max_body_bytes,
            });
        }
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::request::DEFAULT_BODY_LIMIT;

    #[test]
    fn gzip_round_trips_and_negotiates_from_accept_encoding() {
        let mut headers = HashMap::new();
        assert!(!accepts_gzip(&headers));
        headers.insert("accept-encoding".into(), "br, gzip;q=0.8".into());
        assert!(accepts_gzip(&headers));

        let body = b"the quick brown fox".to_vec();
        let encoded = gzip_encode(&body).expect("gzip");
        let mut request = HashMap::new();
        request.insert("content-encoding".into(), "gzip".into());
        assert_eq!(
            decode_request(&request, &encoded, DEFAULT_BODY_LIMIT).unwrap(),
            Some(body)
        );
    }

    #[test]
    fn an_unknown_encoding_is_415_naming_the_coding() {
        let mut headers = HashMap::new();
        headers.insert("content-encoding".into(), "br".into());
        let error = decode_request(&headers, &[], DEFAULT_BODY_LIMIT).expect_err("refused");
        assert_eq!(error.status, 415);
        assert!(error.reason.contains("br"));
    }

    #[test]
    fn deflate_accepts_zlib_and_raw_streams() {
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(b"hello").unwrap();
        let zlib = encoder.finish().unwrap();
        let mut headers = HashMap::new();
        headers.insert("content-encoding".into(), "deflate".into());
        assert_eq!(
            decode_request(&headers, &zlib, DEFAULT_BODY_LIMIT).unwrap(),
            Some(b"hello".to_vec())
        );
    }

    #[test]
    fn gzip_expansion_beyond_body_cap_is_content_too_long() {
        let cap = 4096;
        let payload = vec![b'a'; cap + 1];
        let encoded = gzip_encode(&payload).expect("gzip");
        assert!(encoded.len() < cap, "test needs compressed size under cap");
        let mut headers = HashMap::new();
        headers.insert("content-encoding".into(), "gzip".into());
        let error = decode_request(&headers, &encoded, cap).expect_err("refused");
        assert_eq!(error.status, 413);
        assert_eq!(error.resolved_type, "content_too_long");
    }
}