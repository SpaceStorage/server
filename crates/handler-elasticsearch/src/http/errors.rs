//! The documented error envelope and its transport constructors (`T059`).
//!
//! Every refusal carries `{"error":{"type","reason","root_cause":[…]},"status"}`
//! (`contracts/http-surface-increment1.md` §1.4). `root_cause` is always present;
//! `stack_trace` is added only when the request asked for it, and it never
//! contains a credential. A reason phrase is never the legacy `"Error"`.

use serde_json::{json, Value};

use spacestorage_search::SearchError;

/// One HTTP refusal, before it becomes bytes on the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpError {
    pub status: u16,
    /// The documented `error.type` token.
    pub resolved_type: &'static str,
    pub reason: String,
    /// Extra response headers the code requires (`Allow`, `Retry-After`, …).
    pub headers: Vec<(String, String)>,
}

impl HttpError {
    fn new(status: u16, resolved_type: &'static str, reason: impl Into<String>) -> Self {
        Self {
            status,
            resolved_type,
            reason: reason.into(),
            headers: Vec::new(),
        }
    }

    pub fn bad_request(reason: impl Into<String>) -> Self {
        Self::new(400, "illegal_argument_exception", reason)
    }

    pub fn parsing(reason: impl Into<String>) -> Self {
        Self::new(400, "parsing_exception", reason)
    }

    pub fn unsupported_operation(reason: impl Into<String>) -> Self {
        Self::new(400, "unsupported_operation", reason)
    }

    pub fn not_found(reason: impl Into<String>) -> Self {
        Self::new(404, "index_not_found_exception", reason)
    }

    /// A `404` for a named non-index resource (a task id, for example).
    pub fn resource_not_found(kind: &str, id: &str) -> Self {
        Self::new(
            404,
            "resource_not_found_exception",
            format!("no running {kind} matches [{id}]"),
        )
    }

    pub fn method_not_allowed(allow: &[&str]) -> Self {
        let mut error = Self::new(
            405,
            "method_not_allowed",
            format!("method is not allowed on this path; allowed: [{}]", allow.join(", ")),
        );
        error
            .headers
            .push(("Allow".into(), allow.join(", ").to_ascii_uppercase()));
        error
    }

    pub fn not_acceptable(produced: &str) -> Self {
        Self::new(
            406,
            "not_acceptable",
            format!("Accept cannot be satisfied; this build produces [{produced}]"),
        )
    }

    pub fn content_too_long(requested: usize, max: usize) -> Self {
        Self::new(
            413,
            "content_too_long",
            format!("request body is {requested} bytes but the limit is {max} bytes"),
        )
    }

    pub fn unsupported_media_type(accepted: &[&str]) -> Self {
        Self::new(
            415,
            "unsupported_media_type",
            format!("Content-Type is not supported; accepted: [{}]", accepted.join(", ")),
        )
    }

    pub fn unsupported_encoding(encoding: &str) -> Self {
        Self::new(
            415,
            "unsupported_media_type",
            format!("Content-Encoding [{encoding}] is not supported; accepted: [gzip, deflate]"),
        )
    }

    pub fn header_fields_too_large(max: usize) -> Self {
        Self::new(
            431,
            "request_header_fields_too_large",
            format!("request header section exceeds the {max}-byte limit"),
        )
    }

    pub fn rejected(reason: impl Into<String>, retry_after_secs: u64) -> Self {
        let mut error = Self::new(429, "es_rejected_execution_exception", reason);
        error
            .headers
            .push(("Retry-After".into(), retry_after_secs.to_string()));
        error
    }

    pub fn security(reason: impl Into<String>) -> Self {
        let mut error = Self::new(401, "security_exception", reason);
        error.headers.push((
            "WWW-Authenticate".into(),
            "Basic realm=\"SpaceStorage\"".into(),
        ));
        error
    }

    pub fn forbidden(reason: impl Into<String>) -> Self {
        Self::new(403, "security_exception", reason)
    }

    pub fn engine_absent(reason: impl Into<String>) -> Self {
        Self::new(503, "search_engine_unavailable", reason)
    }

    pub fn internal(reason: impl Into<String>) -> Self {
        Self::new(500, "server_error", reason)
    }

    /// Map an engine refusal onto the documented status and code.
    ///
    /// `SearchError::Display` prefixes the code for logs; the wire `reason`
    /// (`contracts/http-surface-increment1.md` §1.4) is the detail alone, since
    /// `error.type` already carries the code.
    pub fn from_search(error: &SearchError) -> Self {
        let text = error.to_string();
        let reason = text
            .strip_prefix(error.code())
            .and_then(|rest| rest.strip_prefix(": "))
            .unwrap_or(&text)
            .to_string();
        Self::new(error.http_status(), error.code(), reason)
    }

    /// The `{"error":{…},"status":…}` body. `error_trace` adds `stack_trace`.
    pub fn envelope(&self, error_trace: bool) -> Value {
        let mut cause = json!({
            "type": self.resolved_type,
            "reason": self.reason,
        });
        if error_trace {
            cause.as_object_mut().expect("object").insert(
                "stack_trace".into(),
                Value::String(format!(
                    "{}: {}\n\tat spacestorage::handler_elasticsearch",
                    self.resolved_type, self.reason
                )),
            );
        }
        json!({
            "error": {
                "type": self.resolved_type,
                "reason": self.reason,
                "root_cause": [cause],
            },
            "status": self.status,
        })
    }

    /// The documented HTTP reason phrase.
    pub fn reason_phrase(&self) -> &'static str {
        super::response::reason_phrase(self.status)
    }
}

impl From<SearchError> for HttpError {
    fn from(error: SearchError) -> Self {
        let mut http = Self::from_search(&error);
        if http.status == 429 {
            // A breaker trip is retryable once the in-flight request finishes;
            // name the wait instead of leaving the client to guess.
            http.headers.push(("Retry-After".into(), "1".into()));
        }
        http
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_error_carries_a_root_cause_and_the_documented_type() {
        let cases = [
            HttpError::bad_request("bad"),
            HttpError::parsing("parse"),
            HttpError::unsupported_operation("later"),
            HttpError::not_found("gone"),
            HttpError::content_too_long(9, 1),
            HttpError::unsupported_media_type(&["application/json"]),
            HttpError::header_fields_too_large(1),
            HttpError::rejected("busy", 1),
            HttpError::security("no auth"),
            HttpError::engine_absent("no search engine is wired into this node"),
        ];
        for error in cases {
            let body = error.envelope(false);
            assert_eq!(body["status"], error.status);
            assert_eq!(body["error"]["type"], error.resolved_type);
            assert!(body["error"]["root_cause"].as_array().unwrap().len() == 1);
            assert!(body["error"].get("stack_trace").is_none());
            assert_ne!(error.reason_phrase(), "Error");
        }
    }

    #[test]
    fn allow_retry_after_and_www_authenticate_are_present() {
        assert_eq!(HttpError::method_not_allowed(&["GET", "HEAD"]).headers[0].0, "Allow");
        assert_eq!(HttpError::rejected("busy", 3).headers[0].0, "Retry-After");
        assert_eq!(HttpError::security("x").headers[0].0, "WWW-Authenticate");
    }

    #[test]
    fn error_trace_adds_a_stack_trace_without_credentials() {
        let body = HttpError::bad_request("no").envelope(true);
        let trace = body["error"]["root_cause"][0]["stack_trace"].as_str().unwrap();
        assert!(trace.contains("no"));
        assert!(!trace.to_ascii_lowercase().contains("password"));
    }
}
