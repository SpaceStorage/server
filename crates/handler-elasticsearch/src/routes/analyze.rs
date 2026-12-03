//! `_analyze` (`T079`, `FR-OS-508`/`FR-OS-510`).
//!
//! Both `POST /_analyze` and `POST /{index}/_analyze` are served; the index
//! form resolves the index's own custom analyzers and the field's declared
//! analyzer. An unknown analyzer or attribute is refused by name with
//! `illegal_argument_exception` and `400` (`contracts/analysis-v1.md` §5/§8).

use crate::routes::{HttpError, RouteContext, RouteReply};

pub fn analyze(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let body = context.json_body(true)?;
    let index = context.params.get("index").map(String::as_str);
    let value = context
        .engine
        .analyze(index, &body)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, value))
}
