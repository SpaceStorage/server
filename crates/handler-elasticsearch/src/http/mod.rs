//! HTTP/1.1 framing for the one Elasticsearch surface (`T056`, `T060`).
//!
//! Request parsing is incremental ([`RequestParser`]): the socket loop feeds
//! bytes and polls, so a partial request never busy-spins and the buffer never
//! grows past the configured header/body limits. Ownership of routes, status
//! codes and bodies stays in `router`/`routes`; this module only turns bytes
//! into a request and back.

use std::collections::HashMap;

use crate::http::errors::HttpError;

pub mod compression;
pub mod errors;
pub mod fuzz;
pub mod request;
pub mod response;

pub use errors::HttpError as Error;
pub use request::{HttpLimits, ParseState, ParsedRequest, RequestParser};
pub use response::{FrameOptions, Response};

/// Media types the handler accepts on a request body (`contracts/http-surface-increment1.md` §1.2).
pub const ACCEPTED_CONTENT_TYPES: [&str; 4] = [
    "application/json",
    "application/x-ndjson",
    "application/vnd.opensearch+json",
    "application/vnd.elasticsearch+json",
];

/// The media type a response body carries.
pub const RESPONSE_CONTENT_TYPE: &str = "application/json; charset=UTF-8";
/// The text media type `_cat` uses for its default format.
pub const TEXT_CONTENT_TYPE: &str = "text/plain; charset=UTF-8";

/// Validate the request `Content-Type`. Returns true when the body is NDJSON.
///
/// An absent header is treated as `application/json`; `_bulk` additionally
/// accepts `application/x-ndjson`. Anything else is `415` naming the accepted
/// set.
pub fn check_content_type(headers: &HashMap<String, String>) -> Result<bool, HttpError> {
    let Some(raw) = headers.get("content-type") else {
        return Ok(false);
    };
    let base = raw
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if base.is_empty() {
        return Ok(false);
    }
    if base == "application/x-ndjson" {
        return Ok(true);
    }
    if ACCEPTED_CONTENT_TYPES.contains(&base.as_str()) {
        return Ok(false);
    }
    Err(HttpError::unsupported_media_type(&ACCEPTED_CONTENT_TYPES))
}

/// `Accept` that excludes JSON is `406` naming the produced type.
pub fn check_accept(headers: &HashMap<String, String>) -> Result<(), HttpError> {
    let Some(raw) = headers.get("accept") else {
        return Ok(());
    };
    for item in raw.split(',') {
        let media = item.split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
        if media.is_empty() {
            continue;
        }
        if media == "*/*"
            || media == "application/*"
            || media == "application/json"
            || media.ends_with("+json")
            || media == "text/plain"
            || media == "text/*"
            || media == "*"
        {
            return Ok(());
        }
    }
    Err(HttpError::not_acceptable(RESPONSE_CONTENT_TYPE))
}

/// The header map the router sees: repeated headers are joined with `, ` as
/// RFC 9110 allows, so a value is never silently dropped.
pub fn header_map(headers: &[(String, String)]) -> HashMap<String, String> {
    let mut out: HashMap<String, String> = HashMap::new();
    for (name, value) in headers {
        out.entry(name.clone())
            .and_modify(|existing| {
                existing.push_str(", ");
                existing.push_str(value);
            })
            .or_insert_with(|| value.clone());
    }
    out
}
