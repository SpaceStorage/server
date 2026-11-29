//! `REPORT` type operations and the canonical carrier (022 T067/T068): the
//! SpaceStorage type op lowered through `protocol-core` into the shared typed
//! engine; other reports → `403 <D:supported-report>`; non-native types via the
//! `application/vnd.spacestorage.canonical+json; v=1` carrier (US9; FR-011;
//! research R13).
//!
//! Wire shape (`002` `protocols/webdav.md`):
//! `<spacestorage:op name="knn"><spacestorage:args>{canonical op-args}</spacestorage:args></spacestorage:op>`
//! → `200 OK` with `<spacestorage:result>` carrying the canonical `op-result` on
//! the shared execution stack. Any other report name is refused with
//! `403 <D:supported-report>` naming it and **nothing** is executed.

use crate::dispatch::{SessionState, WebDavReply, WebDavRequest};
use crate::props;
use crate::router::Route;
use crate::xml;

/// Content type of the canonical entity-body carrier for non-native types.
pub const CANONICAL_CONTENT_TYPE: &str = "application/vnd.spacestorage.canonical+json; v=1";

/// A parsed `REPORT` request body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportBody {
    /// A SpaceStorage type operation (`<spacestorage:op name="…">`).
    TypeOp { name: String, args: String },
    /// Any other report root element (e.g. `expand-property`), named by local
    /// name; refused with `403 <D:supported-report>`.
    Other { report_name: String },
}

/// Parse a `REPORT` body. `<spacestorage:op>` in the `urn:spacestorage`
/// namespace is a type op; every other root element is a foreign report.
pub fn parse_report(body: &[u8]) -> Result<ReportBody, String> {
    if body.is_empty() {
        return Err("REPORT requires a body".into());
    }
    let text = String::from_utf8_lossy(body);
    let roots = props::parse_dom(&text)?;
    let root = roots.into_iter().next().ok_or("empty REPORT body")?;
    if root.ns == xml::SPACESTORAGE_NS && root.local == "op" {
        let name = props::attr(&root, "name").unwrap_or("").trim().to_string();
        if name.is_empty() {
            return Err("spacestorage:op requires a name attribute".into());
        }
        let args = props::find_child(&root, xml::SPACESTORAGE_NS, "args")
            .map(|n| n.text.clone())
            .unwrap_or_default();
        Ok(ReportBody::TypeOp { name, args })
    } else {
        Ok(ReportBody::Other {
            report_name: root.local,
        })
    }
}

/// Handle a `REPORT`: a SpaceStorage type op runs on the shared stack; any other
/// report is refused naming it (FR-011; US9 sc.1/2/5).
pub fn handle_report(session: &mut SessionState, req: &WebDavRequest, route: &Route) -> WebDavReply {
    let body = crate::dispatch::body_bytes(req);
    let parsed = match parse_report(body) {
        Ok(p) => p,
        Err(e) => return WebDavReply::text(400, "malformed_xml", e),
    };
    match parsed {
        ReportBody::Other { report_name } => WebDavReply::bytes(
            403,
            "application/xml; charset=utf-8",
            xml::supported_report_error(&report_name).into_bytes(),
        ),
        ReportBody::TypeOp { name, args } => run_type_op(session, route, &name, &args),
    }
}

/// Run a SpaceStorage type op on the container named by the route.
fn run_type_op(session: &mut SessionState, route: &Route, op: &str, args: &str) -> WebDavReply {
    let Some(container) = route.container.clone() else {
        return WebDavReply::text(400, "invalid_path", "REPORT requires a container path");
    };
    if !session.bucket_exists(&container) {
        return WebDavReply::text(404, "not_found", format!("/{container}"));
    }
    // An unwired vector seam is an honest `501 not implemented`, never a silent
    // success or a `500`.
    let Some(cap) = session.vector.clone() else {
        return not_supported_reply(op, "vector capability is not wired on this deployment");
    };
    match crate::vector::emit_vector_type_op(
        &session.catalog,
        &session.namespace,
        &cap,
        &container,
        op,
        args,
    ) {
        Ok(result) => {
            let canonical = canonical_result_bytes(&result);
            let body = xml::render_op_result(op, &result.tag, &canonical);
            WebDavReply::bytes(200, "application/xml; charset=utf-8", body.into_bytes())
        }
        Err(reply) => reply,
    }
}

/// The canonical `op-result` bytes from a `QueryResult`: the shared stack's
/// `$type` envelope in `blob` when present, else a JSON summary of the tabular
/// result (never an empty body).
fn canonical_result_bytes(result: &spacestorage_query::QueryResult) -> String {
    if let Some(blob) = &result.blob {
        if let Ok(s) = std::str::from_utf8(blob) {
            return s.to_string();
        }
    }
    serde_json::json!({
        "tag": result.tag,
        "columns": result.columns,
        "rows": result.rows,
    })
    .to_string()
}

/// A `501 Not Implemented` refusal naming an unsupported operation/capability
/// with the shared `X-SpaceStorage-Error: not_supported` cause (US9 sc.5;
/// US10; `contracts/errors.md`).
pub(crate) fn not_supported_reply(op: &str, detail: &str) -> WebDavReply {
    WebDavReply::text(
        501,
        "not_supported",
        format!("operation `{op}` is not supported: {detail}"),
    )
    .header("X-SpaceStorage-Error", "not_supported")
    .header("X-SpaceStorage-Capability", op.to_string())
}

/// Map a shared-stack [`ExecError`](spacestorage_query::error::ExecError) onto a
/// WebDAV reply: a not-supported op names it (`501 not_supported`); a timeout /
/// quorum failure reuses the S3 extension cause; anything else is `500`.
pub(crate) fn exec_error_reply(
    op: &str,
    e: &spacestorage_query::error::ExecError,
) -> WebDavReply {
    use spacestorage_query::error::ExecError;
    match e {
        ExecError::NotSupported(_)
        | ExecError::NotSupportedByType { .. }
        | ExecError::UnsupportedByType { .. } => not_supported_reply(op, &e.to_string()),
        ExecError::Timeout => WebDavReply::text(504, "timeout", e.to_string())
            .header("X-SpaceStorage-Error", "timeout"),
        ExecError::QuorumUnsatisfiable => {
            WebDavReply::text(503, "quorum_unsatisfiable", e.to_string())
                .header("X-SpaceStorage-Error", "quorum_unsatisfiable")
        }
        other => WebDavReply::text(500, "server_error", other.to_string()),
    }
}
