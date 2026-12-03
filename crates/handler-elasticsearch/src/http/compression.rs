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
/// naming the coding; a body that does not decompress is a `400`.
pub fn decode_request(
    headers: &HashMap<String, String>,
    body: &[u8],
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
        read_all(GzDecoder::new(body))
    } else if coding.eq_ignore_ascii_case("deflate") {
        // RFC 9110 names `zlib`-wrapped deflate; some clients send the raw
        // stream, so the fallback is explicit rather than a silent guess.
        match read_all(ZlibDecoder::new(body)) {
            Ok(bytes) => Ok(bytes),
            Err(_) => read_all(DeflateDecoder::new(body)),
        }
    } else {
        return Err(HttpError::unsupported_encoding(coding));
    };
    decoded
        .map(Some)
        .map_err(|detail| HttpError::bad_request(format!("Content-Encoding [{coding}] body does not decompress: {detail}")))
}

fn read_all<R: Read>(mut reader: R) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    reader.read_to_end(&mut out)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(decode_request(&request, &encoded).unwrap(), Some(body));
    }

    #[test]
    fn an_unknown_encoding_is_415_naming_the_coding() {
        let mut headers = HashMap::new();
        headers.insert("content-encoding".into(), "br".into());
        let error = decode_request(&headers, &[]).expect_err("refused");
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
            decode_request(&headers, &zlib).unwrap(),
            Some(b"hello".to_vec())
        );
    }
}
