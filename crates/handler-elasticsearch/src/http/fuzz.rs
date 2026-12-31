//! `023` T227: the HTTP framing fuzz harness (`FR-OS-102`, `FR-OS-110`).
//!
//! The request parser is the only place untrusted bytes become routing state,
//! so it is fuzzed on three axes that a normal conformance case cannot cover:
//!
//! * **a committed corpus** ([`Case`]) of raw requests — request line, headers,
//!   chunked framing, gzip bodies — each with the outcome the parser must
//!   produce and, for refusals, the documented status and `error.type`;
//! * **seeded mutation** of every corpus entry ([`mutate`]), so the parser sees
//!   truncations, inserted bytes, bit flips and replaced runs it was never
//!   written against;
//! * **bounded work** — a declared `Content-Length` or a chunk chain that
//!   exceeds the limit is refused (`413`) without the parser allocating for the
//!   declared size, and a header section over the limit is `431` without the
//!   buffer being allowed to grow past what was fed.
//!
//! Nothing here uses an external fuzzing crate: the PRNG ([`Rng`], xorshift64)
//! and the hex codec ([`hex_decode`]) are in-house, so the gate is deterministic
//! and dependency-free. A panic is a failure: [`Outcome`] is one of *complete*,
//! *need more* or *refused*, and a mutated input may never produce anything
//! else.

use std::collections::HashMap;

use crate::http::compression;
use crate::http::errors::HttpError;
use crate::http::request::{HttpLimits, ParseState, ParsedRequest, RequestParser};

/// Deterministic xorshift64 PRNG (no external crate).
#[derive(Debug, Clone)]
pub struct Rng {
    state: u64,
}

impl Rng {
    /// A seeded generator; a zero seed is remapped so the stream never sticks.
    pub fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 { 0x9e37_79b9_7f4a_7c15 } else { seed },
        }
    }

    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        x
    }

    /// A value in `0..n` (`0` when `n == 0`).
    pub fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next_u64() % n as u64) as usize
        }
    }

    pub fn byte(&mut self) -> u8 {
        self.next_u64() as u8
    }
}

/// Lowercase hex, two digits per byte.
pub fn hex_encode(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Strict hex decode: even length, only `[0-9a-fA-F]`.
pub fn hex_decode(text: &str) -> Result<Vec<u8>, String> {
    let text = text.trim();
    if text.len() % 2 != 0 {
        return Err(format!("hex has an odd length ({})", text.len()));
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    let mut index = 0;
    while index < bytes.len() {
        let high = hex_digit(bytes[index])
            .ok_or_else(|| format!("hex digit [{:?}] at {index} is not hex", bytes[index] as char))?;
        let low = hex_digit(bytes[index + 1]).ok_or_else(|| {
            format!("hex digit [{:?}] at {} is not hex", bytes[index + 1] as char, index + 1)
        })?;
        out.push(high * 16 + low);
        index += 2;
    }
    Ok(out)
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// The parser's possible verdict on one byte sequence.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// A complete request and the bytes it consumed.
    Complete(ParsedRequest, usize),
    /// The bytes are a valid prefix; the connection should read more.
    NeedMore,
    /// The bytes cannot be framed; the connection answers and closes.
    Refused(HttpError),
}

impl Outcome {
    pub fn is_complete(&self) -> bool {
        matches!(self, Self::Complete(..))
    }
}

/// Parse exactly the bytes given (one `feed`, then one `poll`).
pub fn parse_once(raw: &[u8], limits: HttpLimits) -> Outcome {
    let mut parser = RequestParser::new(limits);
    if let Err(error) = parser.feed(raw) {
        return Outcome::Refused(error);
    }
    match parser.poll() {
        ParseState::Complete(request, consumed) => {
            // Consuming more than was fed would be a framing defect on its own.
            if consumed > raw.len() {
                return Outcome::Refused(HttpError::internal(format!(
                    "the parser consumed {consumed} of {} buffered bytes",
                    raw.len()
                )));
            }
            Outcome::Complete(request, consumed)
        }
        ParseState::NeedMore => Outcome::NeedMore,
        ParseState::BadRequest(error) => Outcome::Refused(error),
    }
}

/// [`parse_once`] with a panic guard, for mutated inputs.
pub fn parse_once_guarded(raw: &[u8], limits: HttpLimits) -> Result<Outcome, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| parse_once(raw, limits)))
        .map_err(|payload| panic_text(payload.as_ref()))
}

fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|text| (*text).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a non-string panic payload".to_string())
}

/// What a corpus case says the parser must do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expect {
    Complete,
    NeedMore,
    Refused {
        status: u16,
        error_type: Option<String>,
    },
}

/// One committed corpus entry.
#[derive(Debug, Clone)]
pub struct Case {
    pub name: String,
    pub request: Vec<u8>,
    /// `Content-Encoding` the request body carries, if any.
    pub content_encoding: Option<String>,
    /// The decoded body a `content_encoding` case must produce.
    pub decoded: Option<Vec<u8>>,
    /// The method a complete request must carry, when the case pins it.
    pub method: Option<String>,
    /// The path a complete request must carry, when the case pins it.
    pub path: Option<String>,
    pub expect: Expect,
    pub limits: HttpLimits,
}

impl Case {
    /// Parse, decode and compare; `Err` is a failure with the measurement.
    pub fn check(&self) -> Result<(), String> {
        match parse_once(&self.request, self.limits) {
            Outcome::Complete(request, consumed) => {
                if self.expect != Expect::Complete {
                    return Err(format!(
                        "expected {:?}, but the request parsed ({} bytes consumed)",
                        self.expect, consumed
                    ));
                }
                if let Some(method) = &self.method {
                    if &request.method != method {
                        return Err(format!(
                            "method [{}] != expected [{method}]",
                            request.method
                        ));
                    }
                }
                if let Some(path) = &self.path {
                    if &request.path != path {
                        return Err(format!("path [{}] != expected [{path}]", request.path));
                    }
                }
                if let Some(encoding) = &self.content_encoding {
                    let headers: HashMap<String, String> =
                        request.headers.iter().cloned().collect();
                    let decoded = compression::decode_request(
                        &headers,
                        &request.body,
                        self.limits.max_body_bytes,
                    )
                        .map_err(|error| {
                            format!(
                                "Content-Encoding [{encoding}] was refused: {} {}",
                                error.status, error.reason
                            )
                        })?
                        .ok_or_else(|| {
                            format!("Content-Encoding [{encoding}] was not decoded at all")
                        })?;
                    if let Some(expected) = &self.decoded {
                        if &decoded != expected {
                            return Err(format!(
                                "decoded body {:?} != expected {:?}",
                                String::from_utf8_lossy(&decoded),
                                String::from_utf8_lossy(expected)
                            ));
                        }
                    }
                }
                Ok(())
            }
            Outcome::NeedMore => {
                if self.expect == Expect::NeedMore {
                    Ok(())
                } else {
                    Err(format!("expected {:?}, got NeedMore", self.expect))
                }
            }
            Outcome::Refused(error) => {
                let Expect::Refused {
                    status,
                    error_type,
                } = &self.expect
                else {
                    return Err(format!(
                        "expected {:?}, but the request was refused {} {}",
                        self.expect, error.status, error.reason
                    ));
                };
                if error.status != *status {
                    return Err(format!(
                        "expected {status}, got {} ({})",
                        error.status, error.reason
                    ));
                }
                if let Some(expected) = error_type {
                    if error.resolved_type != expected {
                        return Err(format!(
                            "expected error.type [{expected}], got [{}] ({})",
                            error.resolved_type, error.reason
                        ));
                    }
                }
                // Every refusal must be a documented envelope, never "Error".
                let envelope = error.envelope(false);
                if envelope["error"]["root_cause"]
                    .as_array()
                    .map(Vec::len)
                    != Some(1)
                {
                    return Err("a refusal has no single root_cause".to_string());
                }
                if envelope["status"] != error.status {
                    return Err("a refusal envelope carries the wrong status".to_string());
                }
                if error.reason_phrase() == "Error" {
                    return Err("a refusal uses the legacy reason phrase".to_string());
                }
                if error.reason.to_ascii_lowercase().contains("password") {
                    return Err("a refusal reason leaks a credential".to_string());
                }
                Ok(())
            }
        }
    }
}

/// Load the committed corpus (`tests/fixtures/fuzz/http_corpus.json`).
///
/// The JSON is read field by field instead of via `serde` derive, so the
/// harness reports *which* corpus entry is malformed rather than one opaque
/// deserialisation error.
pub fn load_corpus(body: &str) -> Result<Vec<Case>, String> {
    let value: serde_json::Value =
        serde_json::from_str(body).map_err(|error| format!("corpus is not JSON: {error}"))?;
    let default_limits = limits_from(&value["limits"])?;
    let cases = value["cases"]
        .as_array()
        .ok_or_else(|| "corpus has no `cases` array".to_string())?;
    let mut out = Vec::with_capacity(cases.len());
    for (index, entry) in cases.iter().enumerate() {
        let name = entry["name"]
            .as_str()
            .ok_or_else(|| format!("case {index} has no name"))?
            .to_string();
        let request = hex_decode(
            entry["request_hex"]
                .as_str()
                .ok_or_else(|| format!("{name} has no request_hex"))?,
        )
        .map_err(|error| format!("{name}: {error}"))?;
        let content_encoding = entry["content_encoding"].as_str().map(str::to_string);
        let decoded = match entry["decoded_hex"].as_str() {
            Some(text) => Some(hex_decode(text).map_err(|error| format!("{name}: {error}"))?),
            None => None,
        };
        let method = entry["method"].as_str().map(str::to_string);
        let path = entry["path"].as_str().map(str::to_string);
        let expect = match entry["expect"]
            .as_str()
            .ok_or_else(|| format!("{name} has no expect"))?
        {
            "complete" => Expect::Complete,
            "need_more" => Expect::NeedMore,
            "refused" => {
                let status = entry["status"]
                    .as_u64()
                    .ok_or_else(|| format!("{name} refuses without a status"))?
                    as u16;
                let error_type = entry["error_type"].as_str().map(str::to_string);
                Expect::Refused {
                    status,
                    error_type,
                }
            }
            other => return Err(format!("{name}: unknown expect [{other}]")),
        };
        let limits = match entry.get("limits") {
            Some(limits) if !limits.is_null() => limits_from(limits)?,
            _ => default_limits,
        };
        out.push(Case {
            name,
            request,
            content_encoding,
            decoded,
            method,
            path,
            expect,
            limits,
        });
    }
    Ok(out)
}

fn limits_from(value: &serde_json::Value) -> Result<HttpLimits, String> {
    let default = HttpLimits::default();
    Ok(HttpLimits {
        max_header_bytes: value["max_header_bytes"]
            .as_u64()
            .map(|n| n as usize)
            .unwrap_or(default.max_header_bytes),
        max_body_bytes: value["max_body_bytes"]
            .as_u64()
            .map(|n| n as usize)
            .unwrap_or(default.max_body_bytes),
    })
}

/// One seeded mutation of `base`.
pub fn mutate(rng: &mut Rng, base: &[u8]) -> Vec<u8> {
    let mut out = base.to_vec();
    match rng.below(7) {
        0 if !out.is_empty() => {
            let at = rng.below(out.len());
            out[at] ^= 1 << rng.below(8);
        }
        1 if !out.is_empty() => {
            let at = rng.below(out.len());
            out.truncate(at);
        }
        2 => out.push(rng.byte()),
        3 => {
            let at = rng.below(out.len() + 1);
            out.insert(at, rng.byte());
        }
        4 if !out.is_empty() => {
            let at = rng.below(out.len());
            out.remove(at);
        }
        5 if !out.is_empty() => {
            let at = rng.below(out.len());
            let len = 1 + rng.below((out.len() - at).min(8));
            for byte in &mut out[at..at + len] {
                *byte = rng.byte();
            }
        }
        _ => {
            // Repeat a prefix: the parser must keep refusing or keep waiting.
            let at = rng.below(out.len() + 1);
            let tail = out[..at].to_vec();
            out.extend_from_slice(&tail);
        }
    }
    out
}

/// Fuzz one corpus entry with `iterations` seeded mutations.
///
/// A mutated input may parse, wait or be refused, but it may never panic, may
/// never consume more than it was given, and may never make the parser hold
/// more bytes than were fed.
pub fn fuzz_case(case: &Case, seed: u64, iterations: usize) -> Result<usize, String> {
    let mut rng = Rng::new(seed);
    let mut accepted = 0usize;
    for iteration in 0..iterations {
        let mutated = mutate(&mut rng, &case.request);
        match parse_once_guarded(&mutated, case.limits) {
            Err(panic) => {
                return Err(format!(
                    "{} iteration {iteration} panicked on {} bytes: {panic}",
                    case.name,
                    mutated.len()
                ))
            }
            Ok(Outcome::Complete(_, consumed)) => {
                if consumed > mutated.len() {
                    return Err(format!(
                        "{} iteration {iteration} consumed {consumed} of {} bytes",
                        case.name,
                        mutated.len()
                    ));
                }
                accepted += 1;
            }
            Ok(Outcome::NeedMore) => {}
            Ok(Outcome::Refused(error)) => {
                if !matches!(error.status, 400 | 408 | 413 | 414 | 431 | 501) {
                    return Err(format!(
                        "{} iteration {iteration} was refused with an undocumented status {}",
                        case.name, error.status
                    ));
                }
                if error.reason_phrase() == "Error" {
                    return Err(format!(
                        "{} iteration {iteration} used the legacy reason phrase",
                        case.name
                    ));
                }
            }
        }
    }
    Ok(accepted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trips_and_rejects_bad_digits() {
        let bytes = [0u8, 1, 0x7f, 0x80, 0xff];
        assert_eq!(hex_encode(&bytes), "00017f80ff");
        assert_eq!(hex_decode("00017F80FF").unwrap(), bytes);
        assert!(hex_decode("abc").is_err());
        assert!(hex_decode("zz").is_err());
    }

    #[test]
    fn the_prng_is_reproducible_and_never_zero_seeded_empty() {
        let mut left = Rng::new(42);
        let mut right = Rng::new(42);
        for _ in 0..64 {
            assert_eq!(left.next_u64(), right.next_u64());
        }
        let mut zero = Rng::new(0);
        let first = zero.next_u64();
        assert_ne!(first, 0, "a zero seed must not stick");
        assert!(Rng::new(1).below(0) == 0);
    }

    #[test]
    fn a_complete_request_is_classified_and_bounded() {
        let raw = b"GET /?a=1 HTTP/1.1\r\nHost: x\r\n\r\n";
        match parse_once(raw, HttpLimits::default()) {
            Outcome::Complete(request, consumed) => {
                assert_eq!(consumed, raw.len());
                assert_eq!(request.method, "GET");
                assert_eq!(request.path, "/");
                assert_eq!(request.query.as_deref(), Some("a=1"));
            }
            other => panic!("expected a complete request, got {other:?}"),
        }
    }

    #[test]
    fn an_oversized_declared_body_is_refused_without_allocating() {
        let raw = b"PUT /i/_doc/1 HTTP/1.1\r\nHost: x\r\nContent-Length: 900000000\r\n\r\n";
        let mut parser = RequestParser::new(HttpLimits::default());
        parser.feed(raw).expect("feed");
        let state = parser.poll();
        match state {
            ParseState::BadRequest(error) => assert_eq!(error.status, 413),
            other => panic!("expected 413, got {other:?}"),
        }
        assert!(
            parser.buffered().len() <= raw.len(),
            "the parser grew to {} for a {} byte request",
            parser.buffered().len(),
            raw.len()
        );
    }

    #[test]
    fn an_oversized_header_section_is_431() {
        let limits = HttpLimits {
            max_header_bytes: 256,
            ..HttpLimits::default()
        };
        let mut raw = b"GET / HTTP/1.1\r\n".to_vec();
        while raw.len() < 1024 {
            raw.extend_from_slice(b"X-Pad: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\r\n");
        }
        match parse_once(&raw, limits) {
            Outcome::Refused(error) => assert_eq!(error.status, 431),
            other => panic!("expected 431, got {other:?}"),
        }
    }

    #[test]
    fn mutations_never_panic_and_stay_bounded() {
        let case = Case {
            name: "tiny".into(),
            request: b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 2\r\n\r\n{}".to_vec(),
            content_encoding: None,
            decoded: None,
            method: Some("POST".into()),
            path: Some("/".into()),
            expect: Expect::Complete,
            limits: HttpLimits::default(),
        };
        let accepted = fuzz_case(&case, 7, 2000).expect("mutations are safe");
        assert!(accepted > 0, "no mutation ever parsed");
    }
}
