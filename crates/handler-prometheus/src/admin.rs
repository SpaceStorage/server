//! `/api/v1/admin/tsdb/{delete_series,clean_tombstones,snapshot}` under the
//! `014` admin right (`021` T161; FR-121; contracts/prometheus-http §6).
//!
//! Every endpoint is checked **before** it parses a matcher or touches the
//! engine: a principal without the container admin right is refused
//! `AdminRightMissing { operation, right }` naming both, and nothing is
//! mutated. The three operations are the engine's own admin path
//! ([`spacestorage_timeseries::TimeSeriesEngine::delete_series`],
//! `clean_tombstones`, `snapshot`), so the tombstone, cleanup and snapshot
//! semantics are exactly the engine's — the handler only translates parameters
//! and renders the Prometheus envelope.
//!
//! `delete_series` hides `ts <= through` for every matched series. Prometheus
//! also sends a `start` when deleting a range; the engine tombstone is a prefix
//! tombstone, so `start` is validated against `end` and the deletion boundary
//! stays `end` (or `now`), which is the documented behaviour of
//! `contracts/prometheus-http.md` §6 and `storage-layout.md` §9.

use crate::errors::{PrometheusError, success};
use crate::handler::{HttpRequest, HttpResponse, PrometheusHandler};
use crate::query_api::{self, Params};
use spacestorage_authz::Verb;
use spacestorage_timeseries::{Matcher, TimeseriesError};

/// Delete-by-`match[]` path.
pub const DELETE_SERIES_PATH: &str = "/api/v1/admin/tsdb/delete_series";
/// Tombstone-reclaim path.
pub const CLEAN_TOMBSTONES_PATH: &str = "/api/v1/admin/tsdb/clean_tombstones";
/// Snapshot path.
pub const SNAPSHOT_PATH: &str = "/api/v1/admin/tsdb/snapshot";

/// Every admin TSDB path this entrypoint knows.
pub const ADMIN_PATHS: &[&str] = &[DELETE_SERIES_PATH, CLEAN_TOMBSTONES_PATH, SNAPSHOT_PATH];

/// The `014` right every admin TSDB operation requires, by its stable name.
pub const ADMIN_RIGHT: &str = "container_admin";

/// Whether a path belongs to the admin TSDB surface.
pub fn is_admin_path(path: &str) -> bool {
    ADMIN_PATHS.contains(&path)
}

/// Stable operation name for one admin TSDB path.
pub(crate) fn operation_for_path(path: &str) -> Option<&'static str> {
    match path {
        DELETE_SERIES_PATH => Some("delete_series"),
        CLEAN_TOMBSTONES_PATH => Some("clean_tombstones"),
        SNAPSHOT_PATH => Some("snapshot"),
        _ => None,
    }
}

/// The refusal for an admin path that this build cannot serve.
///
/// Kept for the surface that is recognised but not routed (there is none today;
/// the three paths above are implemented), so a future path still answers a
/// named Prometheus reason instead of a bare `404`.
pub fn refusal(path: &str) -> PrometheusError {
    PrometheusError::unavailable(format!(
        "admin_tsdb: capability={path} is not implemented in this build"
    ))
}

/// The refusal naming both the operation and the missing right.
pub(crate) fn missing_right(operation: &str) -> PrometheusError {
    PrometheusError::from_engine(&spacestorage_timeseries::EngineError::Timeseries(
        TimeseriesError::AdminRightMissing {
            operation: operation.to_string(),
            right: ADMIN_RIGHT.to_string(),
        },
    ))
    .with_status(403)
}

impl PrometheusHandler {
    /// Dispatch one admin TSDB request (`021` T161).
    ///
    /// The right is checked first: a refusal happens before `match[]` is parsed
    /// and before the engine is asked for anything, so a denied request cannot
    /// leave a tombstone, a cleanup or an artifact behind.
    pub(crate) async fn admin_tsdb(
        &self,
        request: &HttpRequest,
    ) -> Result<HttpResponse, PrometheusError> {
        let operation = match request.path.as_str() {
            DELETE_SERIES_PATH => "delete_series",
            CLEAN_TOMBSTONES_PATH => "clean_tombstones",
            SNAPSHOT_PATH => "snapshot",
            other => {
                return Err(PrometheusError::not_found(format!(
                    "unknown_endpoint: path={other}"
                )));
            }
        };
        if !self.admin_grants().contains(Verb::CLUSTER_ADMIN) {
            return Err(missing_right(operation));
        }
        match request.path.as_str() {
            DELETE_SERIES_PATH => self.admin_delete_series(request).await,
            CLEAN_TOMBSTONES_PATH => self.admin_clean_tombstones(request).await,
            SNAPSHOT_PATH => self.admin_snapshot(request).await,
            _ => unreachable!("the operation match above covers every admin path"),
        }
    }

    /// `POST|PUT /api/v1/admin/tsdb/delete_series?match[]=…&start=…&end=…`.
    async fn admin_delete_series(
        &self,
        request: &HttpRequest,
    ) -> Result<HttpResponse, PrometheusError> {
        require_admin_method(request, &["POST", "PUT"])?;
        let params = Params::from_pairs(&request.api_pairs()?)?;
        let (matchers, through) = delete_arguments(&params, self.now_ms())?;
        let container = self.route_matches(&params.matches)?;
        let engine = self.engine(&container)?;
        engine
            .delete_series(matchers, Some(through))
            .await
            .map_err(|error| PrometheusError::from_engine(&error))?;
        // Prometheus answers `204 No Content` for a delete.
        Ok(HttpResponse::no_content())
    }

    /// `PUT|POST /api/v1/admin/tsdb/clean_tombstones`.
    async fn admin_clean_tombstones(
        &self,
        request: &HttpRequest,
    ) -> Result<HttpResponse, PrometheusError> {
        require_admin_method(request, &["POST", "PUT"])?;
        // The engine cleans every container it serves; an explicit container is
        // routed when the request names one, otherwise the default is used so a
        // single-container deployment needs no parameter.
        let params = Params::from_pairs(&request.api_pairs()?)?;
        let container = self.route_matches(&params.matches)?;
        let engine = self.engine(&container)?;
        let outcome = engine
            .clean_tombstones()
            .await
            .map_err(|error| PrometheusError::from_engine(&error))?;
        Ok(HttpResponse::json(
            200,
            &success(serde_json::json!({
                "container": container,
                "reclaimed_bytes": outcome.reclaimed_bytes,
                "removed_samples": outcome.removed_samples,
                "rewritten_parts": outcome.rewritten_parts,
                "removed_parts": outcome.removed_parts,
                "cleaned_tombstones": outcome.cleaned,
            })),
        ))
    }

    /// `POST /api/v1/admin/tsdb/snapshot`.
    async fn admin_snapshot(&self, request: &HttpRequest) -> Result<HttpResponse, PrometheusError> {
        require_admin_method(request, &["POST"])?;
        let params = Params::from_pairs(&request.api_pairs()?)?;
        let container = self.route_matches(&params.matches)?;
        let engine = self.engine(&container)?;
        let outcome = engine
            .snapshot()
            .await
            .map_err(|error| PrometheusError::from_engine(&error))?;
        let artifact = &outcome.artifact;
        Ok(HttpResponse::json(
            200,
            &success(serde_json::json!({
                "name": artifact.snapshot_id,
                "path": artifact.dir,
                "container": container,
                "samples": outcome.verified_samples,
                "point_in_time": {
                    "ts_ms": artifact.point_in_time.ts_ms,
                    "lsn": artifact.point_in_time.lsn,
                },
                "layout": "spacestorage-container-artifact",
                "not": [
                    "a Prometheus TSDB snapshot directory",
                    "a shippable remote block",
                ],
            })),
        ))
    }
}

/// `delete_series` parameters: at least one `match[]`, `through = end | now`.
fn delete_arguments(params: &Params, now_ms: i64) -> Result<(Vec<Matcher>, i64), PrometheusError> {
    if params.matches.is_empty() {
        return Err(PrometheusError::bad_data(
            "delete_series: match[] is required (an unqualified delete would select every series)",
        ));
    }
    let mut matchers = Vec::new();
    for selector in &params.matches {
        matchers.extend(query_api::parse_matchers(selector)?);
    }
    let through = params.end_ms.unwrap_or(now_ms);
    if let Some(start) = params.start_ms {
        if start > through {
            return Err(PrometheusError::bad_data(format!(
                "delete_series: start {start} is after end {through}"
            )));
        }
    }
    Ok((matchers, through))
}

/// The admin surface's accepted methods, with a named `405`.
fn require_admin_method(request: &HttpRequest, methods: &[&str]) -> Result<(), PrometheusError> {
    if methods
        .iter()
        .any(|method| request.method.eq_ignore_ascii_case(method))
    {
        return Ok(());
    }
    Err(PrometheusError::bad_data(format!(
        "method: {} is not allowed on {} (allowed: {})",
        request.method,
        request.path,
        methods.join(",")
    ))
    .with_status(405))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// T102/T161: the three admin paths are recognised, and the surface no
    /// longer answers the Phase-5 `503 unavailable` stub.
    #[test]
    fn t102_admin_paths_are_recognised_and_named() {
        for path in ADMIN_PATHS {
            assert!(is_admin_path(path));
        }
        assert!(!is_admin_path("/api/v1/query"));
        let refusal = missing_right("delete_series");
        assert_eq!(refusal.status(), 403);
        assert!(refusal.message().contains("admin_right_missing"));
        assert!(refusal.message().contains("delete_series"));
        assert!(refusal.message().contains(ADMIN_RIGHT));
    }

    /// T161: `end` is the deletion boundary, `now` is the default, and `start`
    /// after `end` is refused before anything is stored.
    #[test]
    fn t161_delete_arguments_name_the_through_boundary() {
        let pairs =
            |text: &str| Params::from_pairs(&crate::handler::decode_pairs(text).unwrap()).unwrap();

        let params = pairs("match[]=up%7Bjob%3D%22app%22%7D&end=1");
        let (matchers, through) = delete_arguments(&params, 5_000).unwrap();
        assert_eq!(through, 1_000, "a Prometheus time is Unix seconds");
        assert_eq!(matchers.len(), 2, "__name__ plus job");

        let params = pairs("match[]=up");
        let (_, through) = delete_arguments(&params, 5_000).unwrap();
        assert_eq!(through, 5_000, "a bare delete uses now");

        let params = pairs("match[]=up&start=2000&end=1000");
        assert!(delete_arguments(&params, 5_000).is_err());

        let params = pairs("end=1");
        assert!(delete_arguments(&params, 5_000).is_err());
    }
}
