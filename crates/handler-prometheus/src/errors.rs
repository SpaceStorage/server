//! Prometheus error JSON forms (021 R23; contracts/prometheus-http §7).
//!
//! Every refusal is the Prometheus API envelope with a stable `errorType` in
//! `{bad_data, timeout, internal, unavailable, not_found}` plus the named
//! engine reason. Two properties are load-bearing:
//!
//! * a refusal **never** answers `200` with an empty success payload, and
//! * a partially satisfied remote-read response is never encoded — the error
//!   path is taken instead ([`crate::remote`]).
//!
//! The named time-series taxonomy itself is untouched: this module only decides
//! which Prometheus `errorType` a given [`TimeseriesError`] maps to.

use serde_json::{Value, json};
use spacestorage_timeseries::{EngineError, TimeseriesError};

/// `bad_data`: the request is malformed or names something outside the fence.
pub const ERROR_TYPE_BAD_DATA: &str = "bad_data";
/// `timeout`: a query deadline elapsed before a complete result existed.
pub const ERROR_TYPE_TIMEOUT: &str = "timeout";
/// `internal`: this server failed for a reason the client cannot fix.
pub const ERROR_TYPE_INTERNAL: &str = "internal";
/// `unavailable`: the storage path is not available right now.
pub const ERROR_TYPE_UNAVAILABLE: &str = "unavailable";
/// `not_found`: nothing serves the requested route.
pub const ERROR_TYPE_NOT_FOUND: &str = "not_found";

/// The stable Prometheus `errorType` set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorType {
    BadData,
    Timeout,
    Internal,
    Unavailable,
    NotFound,
}

impl ErrorType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BadData => ERROR_TYPE_BAD_DATA,
            Self::Timeout => ERROR_TYPE_TIMEOUT,
            Self::Internal => ERROR_TYPE_INTERNAL,
            Self::Unavailable => ERROR_TYPE_UNAVAILABLE,
            Self::NotFound => ERROR_TYPE_NOT_FOUND,
        }
    }

    /// The HTTP status paired with the type.
    pub fn http_status(self) -> u16 {
        match self {
            Self::BadData => 400,
            Self::Timeout => 503,
            Self::Internal => 500,
            Self::Unavailable => 503,
            Self::NotFound => 404,
        }
    }

    /// The typed refusal the version negotiation produces (`021` §3).
    pub fn from_wire_version() -> Self {
        Self::BadData
    }
}

/// The refusal shape the remote-write/read version header produces.
///
/// Deliberately handler-local: the closed R23 [`TimeseriesError`] taxonomy has
/// no variant that can name both a `protocol` and a `version` string, and the
/// final negotiation taxonomy is decided in Phase 6 (T115/T121). This struct
/// renders the contract's text and changes nothing else.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unsupported_wire_version: protocol={protocol} version={version} accepted=0.1.0")]
pub struct UnsupportedWireVersion {
    pub protocol: &'static str,
    pub version: String,
}

/// A Prometheus-shaped refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrometheusError {
    error_type: ErrorType,
    error: String,
    status: u16,
}

impl PrometheusError {
    pub fn new(error_type: ErrorType, error: impl Into<String>) -> Self {
        let status = error_type.http_status();
        Self {
            error_type,
            error: error.into(),
            status,
        }
    }

    /// Override the HTTP status, keeping the stable `errorType` (a 403 admin
    /// refusal is still an `internal` envelope).
    pub fn with_status(mut self, status: u16) -> Self {
        self.status = status;
        self
    }

    pub fn bad_data(error: impl Into<String>) -> Self {
        Self::new(ErrorType::BadData, error)
    }

    pub fn not_found(error: impl Into<String>) -> Self {
        Self::new(ErrorType::NotFound, error)
    }

    pub fn unavailable(error: impl Into<String>) -> Self {
        Self::new(ErrorType::Unavailable, error)
    }

    pub fn internal(error: impl Into<String>) -> Self {
        Self::new(ErrorType::Internal, error)
    }

    pub fn error_type(&self) -> ErrorType {
        self.error_type
    }

    pub fn status(&self) -> u16 {
        self.status
    }

    pub fn message(&self) -> &str {
        &self.error
    }

    /// Name the route that produced a refusal, so a `RouteNotFound` names both
    /// the namespace and the missing route (`021` T096/FR-117).
    pub fn with_route(mut self, selector: &str) -> Self {
        self.error.push_str(&format!(" route={selector}"));
        self
    }

    /// The Prometheus API envelope: `status`, `data`, `errorType`, `error`.
    pub fn to_body(&self) -> Value {
        json!({
            "status": "error",
            "data": Value::Null,
            "errorType": self.error_type.as_str(),
            "error": self.error,
        })
    }

    /// Map an engine refusal onto a Prometheus `errorType`.
    ///
    /// The engine's own name is always part of the message, so the Prometheus
    /// error names the reason and not just the category (`021` FR-006).
    pub fn from_engine(error: &EngineError) -> Self {
        let type_ = match error.name() {
            "route_not_found" => ErrorType::NotFound,
            "storage_error" => ErrorType::Unavailable,
            "admin_right_missing" => ErrorType::Internal,
            _ => ErrorType::BadData,
        };
        Self::new(type_, error.to_string())
    }

    pub fn from_timeseries(error: &TimeseriesError) -> Self {
        let type_ = match error {
            TimeseriesError::RouteNotFound { .. } => ErrorType::NotFound,
            TimeseriesError::AdminRightMissing { .. } => ErrorType::Internal,
            _ => ErrorType::BadData,
        };
        Self::new(type_, error.to_string())
    }
}

/// The version refusal becomes a `bad_data` envelope whose message is the
/// `unsupported_wire_version: protocol=… version=…` text (`021` §3).
impl From<UnsupportedWireVersion> for PrometheusError {
    fn from(error: UnsupportedWireVersion) -> Self {
        Self::new(ErrorType::from_wire_version(), error.to_string())
    }
}

/// The success envelope (`status: "success"` + the payload).
pub fn success(data: Value) -> Value {
    json!({ "status": "success", "data": data })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// T091: the envelope carries exactly the four contract fields and a stable
    /// `errorType`, and never reads like a success.
    #[test]
    fn t091_the_error_envelope_is_prometheus_shaped() {
        let error = PrometheusError::bad_data("invalid_matcher: matcher=host=~[");
        let body = error.to_body();
        assert_eq!(body["status"], "error");
        assert_eq!(body["errorType"], "bad_data");
        assert!(body["data"].is_null());
        assert_eq!(body["error"], "invalid_matcher: matcher=host=~[");
        assert_eq!(error.status(), 400);

        // Every stable type renders as itself and owns one HTTP status.
        for (type_, name, status) in [
            (ErrorType::BadData, "bad_data", 400u16),
            (ErrorType::Timeout, "timeout", 503),
            (ErrorType::Internal, "internal", 500),
            (ErrorType::Unavailable, "unavailable", 503),
            (ErrorType::NotFound, "not_found", 404),
        ] {
            assert_eq!(type_.as_str(), name);
            assert_eq!(type_.http_status(), status);
            assert_eq!(
                PrometheusError::new(type_, "x").to_body()["errorType"],
                name
            );
        }

        // `200` + empty success is exactly what the contract forbids.
        assert_ne!(error.status(), 200);
        assert_eq!(
            success(json!({"resultType": "vector"}))["status"],
            "success"
        );
    }

    /// T091: an engine refusal keeps its named reason and picks the category.
    #[test]
    fn t091_engine_refusals_keep_their_named_reason() {
        let engine = EngineError::Timeseries(TimeseriesError::RouteNotFound {
            container: "metrics".into(),
        });
        let error = PrometheusError::from_engine(&engine);
        assert_eq!(error.error_type(), ErrorType::NotFound);
        assert!(error.message().contains("route_not_found"));
        assert!(error.message().contains("metrics"));
    }
}
