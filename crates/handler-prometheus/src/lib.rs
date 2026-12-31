//! SpaceStorage Prometheus entrypoint (021) — one more protocol on its own port
//! (constitution V), translating the Prometheus wire format into the shared
//! `003` abstract datatype interface. It owns no schema and no execution path:
//! remote write/read, the HTTP query API and the admin TSDB API all lower into
//! the shared `005` planner and the same time-series container.
//!
//! **Complete-product only.** `FirstBinary` forbids this handler (021 FR-075);
//! the handler name is additive in the handler inventory (R22).
//!
//! ## Shape
//!
//! * [`remote`] — `POST /api/v1/write` and `POST /api/v1/read`: the in-house
//!   `prompb` codec ([`spacestorage_timeseries::prompb`]) over a snappy block
//!   owned by [`spacestorage_codec`]. The handler never names `snap`.
//! * [`query_api`] — the six read endpoints, each lowered through the PromQL
//!   front end and dispatched through the same capability seam the `005`
//!   planner uses. No PromQL is evaluated here.
//! * [`routing`] — namespace-scoped label-selector rules, declaration order,
//!   first match wins, plus the declared default (`021` FR-117).
//! * [`errors`] — the Prometheus `status`/`data`/`errorType`/`error` envelope.
//! * [`handler`] — the HTTP/1.1 serve loop and the in-process `handle()` used
//!   by conformance; the namespace is bound to the credential and never to the
//!   path, the query string or a tenant header.

pub mod admin;
pub mod auth;
pub mod errors;
pub mod handler;
pub mod query_api;
pub mod remote;
pub mod routing;

pub use errors::{ErrorType, PrometheusError, UnsupportedWireVersion};
pub use handler::{EngineRegistry, HttpRequest, HttpResponse, IdentityRefresh, PrometheusHandler};
pub use routing::{RoutingRule, RoutingTable};

/// The handler's name in the inventory (`021` R22).
pub const HANDLER_NAME: &str = "prometheus";

/// The only remote-write/read wire version this build accepts by name.
///
/// Stock Prometheus sends `0.1.0`, so unmodified Prometheus works; an absent
/// header means the same thing. `2.0.0` (remote write v2, a different message)
/// and an OTLP payload are refused (`021` contracts/prometheus-http §3). The
/// full negotiation matrix and its boundary tests are Phase 6 (T115/T121).
pub const WIRE_VERSION_0_1_0: &str = "0.1.0";

/// The declared accepted set: `0.1.0` and an absent header (`021` T101).
pub const ACCEPTED_WIRE_VERSIONS: &[&str] = &[WIRE_VERSION_0_1_0];

/// Remote-write version header (lower-cased for the header map).
pub const REMOTE_WRITE_VERSION_HEADER: &str = "x-prometheus-remote-write-version";
/// Remote-read version header (lower-cased for the header map).
pub const REMOTE_READ_VERSION_HEADER: &str = "x-prometheus-remote-read-version";

/// `Content-Type` of the prompb request/response bodies.
pub const PROTOBUF_CONTENT_TYPE: &str = "application/x-protobuf";
/// `Content-Encoding` of the prompb request/response bodies.
pub const SNAPPY_ENCODING: &str = "snappy";
/// `Content-Type` of the query-API and error bodies.
pub const JSON_CONTENT_TYPE: &str = "application/json";

/// Whether a version header value is in the declared accepted set.
///
/// An absent or empty header is accepted (stock Prometheus may omit it); any
/// other value — `2.0.0` included — is refused by name, never negotiated down.
pub fn accepts_wire_version(header: Option<&str>) -> bool {
    match header.map(str::trim) {
        None | Some("") => true,
        Some(value) => ACCEPTED_WIRE_VERSIONS
            .iter()
            .any(|accepted| accepted.eq_ignore_ascii_case(value)),
    }
}

/// Refuse a version header outside the declared accepted set.
pub fn check_wire_version(header: Option<&str>) -> Result<(), UnsupportedWireVersion> {
    if accepts_wire_version(header) {
        Ok(())
    } else {
        Err(UnsupportedWireVersion {
            protocol: HANDLER_NAME,
            version: header.unwrap_or_default().trim().to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t101_the_accepted_wire_version_set_is_0_1_0_and_absent_only() {
        assert!(accepts_wire_version(None));
        assert!(accepts_wire_version(Some("")));
        assert!(accepts_wire_version(Some("0.1.0")));
        assert!(accepts_wire_version(Some(" 0.1.0 ")));
        assert!(!accepts_wire_version(Some("2.0.0")));
        assert!(!accepts_wire_version(Some("1.0.0")));
        assert_eq!(ACCEPTED_WIRE_VERSIONS, &["0.1.0"]);

        let refusal = check_wire_version(Some("2.0.0")).unwrap_err();
        assert_eq!(refusal.protocol, "prometheus");
        assert_eq!(refusal.version, "2.0.0");
        assert!(refusal.to_string().starts_with("unsupported_wire_version"));
        assert!(refusal.to_string().contains("protocol=prometheus"));
    }
}
