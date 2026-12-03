//! Status phrases and response framing (`T057`).
//!
//! There is one reason-phrase table (`status_text` is gone: a 429 is
//! `Too Many Requests`, never `"Error"`). `HEAD` frames the same status and
//! headers as `GET` with no body and the `GET` body length in `Content-Length`.
//! Keep-alive is persistent by default and mirrored when the request asked to
//! close (`contracts/http-surface-increment1.md` §1, §1.1).

use serde_json::Value;

use super::compression::{gzip_encode, MIN_GZIP_BYTES};

/// The documented reason phrase for a status code.
pub fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        406 => "Not Acceptable",
        408 => "Request Timeout",
        409 => "Conflict",
        411 => "Length Required",
        413 => "Payload Too Large",
        414 => "URI Too Long",
        415 => "Unsupported Media Type",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        _ => "Unknown",
    }
}

/// One rendered response body.
#[derive(Debug, Clone, PartialEq)]
pub enum Body {
    Json(Value),
    /// `_cat` text, already formatted.
    Text(String),
}

/// Per-response framing options the connection loop owns.
#[derive(Debug, Clone, Default)]
pub struct FrameOptions {
    pub keep_alive: bool,
    pub head: bool,
    pub http_10: bool,
    pub opaque_id: Option<String>,
    /// `opensearch.http.compression` (default true).
    pub compression: bool,
    /// Whether the client advertised gzip.
    pub accepts_gzip: bool,
    /// `?pretty`.
    pub pretty: bool,
    /// `?error_trace`.
    pub error_trace: bool,
}

/// A fully rendered response, before framing.
#[derive(Debug, Clone, PartialEq)]
pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
    pub content_type: &'static str,
    pub headers: Vec<(String, String)>,
}

impl Response {
    pub fn json(status: u16, value: &Value) -> Self {
        Self {
            status,
            body: serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec()),
            content_type: super::RESPONSE_CONTENT_TYPE,
            headers: Vec::new(),
        }
    }

    pub fn text(status: u16, text: impl Into<String>) -> Self {
        Self {
            status,
            body: text.into().into_bytes(),
            content_type: super::TEXT_CONTENT_TYPE,
            headers: Vec::new(),
        }
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

/// Frame one response as HTTP/1.1 bytes. `HEAD` keeps the `Content-Length` of
/// the body it would have sent but writes no body.
pub fn frame(mut response: Response, options: &FrameOptions) -> Vec<u8> {
    let mut extra: Vec<(String, String)> = Vec::new();
    let body_len = response.body.len();
    let mut content_encoding: Option<&'static str> = None;

    if options.compression
        && options.accepts_gzip
        && !options.head
        && body_len >= MIN_GZIP_BYTES
    {
        if let Ok(compressed) = gzip_encode(&response.body) {
            response.body = compressed;
            content_encoding = Some("gzip");
            extra.push(("Vary".into(), "Accept-Encoding".into()));
        }
    }

    let mut out = Vec::with_capacity(response.body.len() + 256);
    out.extend_from_slice(
        format!(
            "HTTP/1.1 {} {}\r\n",
            response.status,
            reason_phrase(response.status)
        )
        .as_bytes(),
    );
    out.extend_from_slice(
        format!("Content-Type: {}\r\n", response.content_type).as_bytes(),
    );
    out.extend_from_slice(b"X-Elastic-Product: Elasticsearch\r\n");
    if let Some(opaque) = &options.opaque_id {
        out.extend_from_slice(format!("X-Opaque-Id: {opaque}\r\n").as_bytes());
    }
    if let Some(encoding) = content_encoding {
        out.extend_from_slice(format!("Content-Encoding: {encoding}\r\n").as_bytes());
    }
    let length = if options.head { body_len } else { response.body.len() };
    out.extend_from_slice(format!("Content-Length: {length}\r\n").as_bytes());
    for (name, value) in response.headers.iter().chain(extra.iter()) {
        out.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
    }
    let close = !options.keep_alive;
    if close {
        out.extend_from_slice(b"Connection: close\r\n");
    } else {
        out.extend_from_slice(b"Connection: keep-alive\r\n");
    }
    out.extend_from_slice(b"\r\n");
    if !options.head {
        out.extend_from_slice(&response.body);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_429_is_too_many_requests_not_error() {
        assert_eq!(reason_phrase(429), "Too Many Requests");
        assert_ne!(reason_phrase(429), "Error");
        assert_eq!(reason_phrase(201), "Created");
        assert_eq!(reason_phrase(405), "Method Not Allowed");
    }

    #[test]
    fn head_keeps_the_get_content_length_and_writes_no_body() {
        let body = json!({"hello": "world"});
        let get = frame(
            Response::json(200, &body),
            &FrameOptions {
                keep_alive: true,
                ..FrameOptions::default()
            },
        );
        let head = frame(
            Response::json(200, &body),
            &FrameOptions {
                keep_alive: true,
                head: true,
                ..FrameOptions::default()
            },
        );
        let get_len = body_length(&get);
        let head_len = body_length(&head);
        assert_eq!(get_len, head_len);
        assert!(get.ends_with(b"}"));
        let head_text = String::from_utf8(head).unwrap();
        assert!(head_text.ends_with("\r\n\r\n"));
    }

    #[test]
    fn keep_alive_is_persistent_by_default_and_mirrors_close() {
        let body = json!({});
        let keep = frame(
            Response::json(200, &body),
            &FrameOptions {
                keep_alive: true,
                ..FrameOptions::default()
            },
        );
        let close = frame(
            Response::json(200, &body),
            &FrameOptions {
                keep_alive: false,
                ..FrameOptions::default()
            },
        );
        assert!(String::from_utf8(keep).unwrap().contains("Connection: keep-alive"));
        assert!(String::from_utf8(close).unwrap().contains("Connection: close"));
    }

    fn body_length(response: &[u8]) -> usize {
        let text = String::from_utf8_lossy(response);
        text.lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .and_then(|value| value.trim().parse::<usize>().ok())
            })
            .expect("content-length")
    }
}
