//! SQL and PPL routes (`T177`; `FR-OS-1201`, `FR-OS-1204`, `FR-OS-1207`).
//!
//! Both front ends lower onto [`spacestorage_search::sql::plan`], which builds
//! the same [`SearchRequest`] the DSL parser builds and runs it through the
//! same `search_with_knn` executor. The route only parses the statement, plans
//! it and projects the real [`SearchResponse`] onto `schema`/`datarows`; it
//! never runs a second query for the same statement.
//!
//! A body member outside the supported set (`parameters`, `time_zone`, a
//! `format` other than `raw`) is refused by name, and a cursor belongs to the
//! namespace that opened it (`FR-OS-1203`, `FR-OS-1209`).

use serde_json::{Map, Value};
use spacestorage_search::query::QueryNode;
use spacestorage_search::sql::compat::{self, closed};
use spacestorage_search::sql::{explain, parse_ppl, parse_sql, plan, SqlQuery};
use spacestorage_search::SearchError;

use crate::http::errors::HttpError;
use crate::routes::{RouteContext, RouteReply};

/// Body members both front ends accept.
const BODY_MEMBERS: [&str; 4] = ["query", "cursor", "fetch_size", "filter"];

/// `POST /_plugins/_sql`.
pub async fn sql(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    run(context, parse_sql).await
}

/// `POST /_plugins/_ppl`.
pub async fn ppl(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    run(context, parse_ppl).await
}

/// `POST /_plugins/_sql/_explain`.
pub fn sql_explain(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    explain_one(context, parse_sql)
}

/// `POST /_plugins/_ppl/_explain`.
pub fn ppl_explain(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    explain_one(context, parse_ppl)
}

/// `POST /_plugins/_sql/close`.
pub fn sql_close(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let body = context.json_body(true)?;
    let cursor = body.get("cursor").and_then(Value::as_str).ok_or_else(|| {
        HttpError::parsing("_sql/close needs a [cursor] string")
    })?;
    compat::close_cursor(cursor, context.engine.namespace()).map_err(HttpError::from)?;
    Ok(RouteReply::json(200, closed()))
}

fn explain_one(
    context: &RouteContext<'_>,
    parse: fn(&str) -> Result<SqlQuery, SearchError>,
) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let body = context.json_body(true)?;
    let (source, extra) = parse_body(&body)?;
    let query = parse(&source).map_err(HttpError::from)?;
    let plan = plan(&query, extra.as_ref()).map_err(HttpError::from)?;
    Ok(RouteReply::json(200, explain(&plan)))
}

async fn run(
    context: &RouteContext<'_>,
    parse: fn(&str) -> Result<SqlQuery, SearchError>,
) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["format"])?;
    check_format(context)?;
    let body = context.json_body(true)?;
    let object = body
        .as_object()
        .ok_or_else(|| HttpError::parsing("the SQL/PPL body must be a JSON object"))?;
    refuse_members(object)?;

    if let Some(cursor) = object.get("cursor").and_then(Value::as_str) {
        if object.contains_key("query") {
            return Err(refusal(
                "sql body member [query]",
                "a cursor page is requested by [cursor] alone; send [query] only to open the \
                 statement",
            ));
        }
        let fetch = object.get("fetch_size");
        if fetch.is_some() {
            return Err(refusal(
                "sql body member [fetch_size]",
                "the page size is fixed when the cursor opens; [fetch_size] is refused on a \
                 cursor page",
            ));
        }
        return next_page(context, cursor).await;
    }

    let (source, extra) = parse_body(&body)?;
    let fetch_size = fetch_size(object.get("fetch_size"))?;
    let query = parse(&source).map_err(HttpError::from)?;
    let filter_value = object.get("filter").cloned();
    let mut plan = plan(&query, extra.as_ref()).map_err(HttpError::from)?;

    // Aggregation buckets are returned in one page: the plan's terms `size`
    // already bounds them, so a cursor would page a result the plan did not ask
    // for. Refuse by name rather than quietly paginate.
    if plan.is_aggregate() && fetch_size.is_some() {
        return Err(refusal(
            "sql body member [fetch_size]",
            "pagination is available for a document projection only; an aggregation \
             statement returns its planned buckets in one page",
        ));
    }

    let page_size = match fetch_size {
        Some(size) => size.min(plan.limit),
        None => plan.limit,
    };
    plan.request.from = u32::try_from(plan.offset).unwrap_or(u32::MAX);
    plan.request.size = u32::try_from(page_size).unwrap_or(u32::MAX);
    plan.request.size_explicit = true;

    let index = context
        .engine
        .resolve_search_target(&plan.index)
        .map_err(HttpError::from)?;
    let response = context
        .engine
        .search_with_knn(&index, &plan.request)
        .await
        .map_err(HttpError::from)?;
    let page = compat::page(&plan, &response).map_err(HttpError::from)?;

    let consumed = u64::from(plan.request.from) + page.rows.len() as u64;
    let has_more = !plan.is_aggregate()
        && page.rows.len() as u64 == page_size
        && consumed < plan.limit;
    let cursor = if has_more {
        let filter = filter_value.filter(|value| !value.is_null());
        Some(
            compat::open_cursor(
                context.engine.namespace(),
                &source,
                consumed,
                page_size,
                filter,
            )
            .map_err(HttpError::from)?,
        )
    } else {
        None
    };
    Ok(RouteReply::json(
        200,
        compat::envelope(&plan, &page, cursor.as_deref()),
    ))
}

async fn next_page(context: &RouteContext<'_>, id: &str) -> Result<RouteReply, HttpError> {
    let state = compat::take_cursor(id, context.engine.namespace()).map_err(HttpError::from)?;
    let query = parse_sql(&state.source)
        .or_else(|_| parse_ppl(&state.source))
        .map_err(HttpError::from)?;
    let extra = match state.filter.as_ref() {
        Some(value) => Some(QueryNode::from_json("/filter", value).map_err(HttpError::from)?),
        None => None,
    };
    let mut plan = plan(&query, extra.as_ref()).map_err(HttpError::from)?;
    plan.request.from = u32::try_from(state.next_from).unwrap_or(u32::MAX);
    plan.request.size = u32::try_from(state.page_size).unwrap_or(u32::MAX);
    plan.request.size_explicit = true;

    let index = context
        .engine
        .resolve_search_target(&plan.index)
        .map_err(HttpError::from)?;
    let response = context
        .engine
        .search_with_knn(&index, &plan.request)
        .await
        .map_err(HttpError::from)?;
    let page = compat::page(&plan, &response).map_err(HttpError::from)?;
    let consumed = state.next_from + page.rows.len() as u64;
    let has_more = page.rows.len() as u64 == state.page_size && consumed < plan.limit;
    if has_more {
        compat::advance_cursor(id, consumed);
        return Ok(RouteReply::json(
            200,
            compat::envelope(&plan, &page, Some(id)),
        ));
    }
    // The last page closes the handle: a further request is refused by name.
    let _ = compat::close_cursor(id, context.engine.namespace());
    Ok(RouteReply::json(200, compat::envelope(&plan, &page, None)))
}

/// Extract `query`/`filter` from a body, refusing every other member.
fn parse_body(body: &Value) -> Result<(String, Option<QueryNode>), HttpError> {
    let object = body
        .as_object()
        .ok_or_else(|| HttpError::parsing("the SQL/PPL body must be a JSON object"))?;
    let source = object
        .get("query")
        .and_then(Value::as_str)
        .ok_or_else(|| HttpError::parsing("the body needs a [query] string"))?;
    let filter = match object.get("filter") {
        Some(Value::Null) | None => None,
        Some(value) => Some(QueryNode::from_json("/filter", value).map_err(HttpError::from)?),
    };
    Ok((source.to_string(), filter))
}

fn refuse_members(object: &Map<String, Value>) -> Result<(), HttpError> {
    for key in object.keys() {
        if BODY_MEMBERS.contains(&key.as_str()) {
            continue;
        }
        if matches!(key.as_str(), "parameters" | "time_zone") {
            return Err(refusal(
                &format!("sql body member [{key}]"),
                "prepared-statement parameters and a session time zone are not implemented in \
                 this build; the statement is lowered in UTC with literal values",
            ));
        }
        return Err(HttpError::parsing(format!(
            "unknown SQL/PPL body member [{key}]"
        )));
    }
    Ok(())
}

fn fetch_size(value: Option<&Value>) -> Result<Option<u64>, HttpError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let size = value.as_u64().ok_or_else(|| {
        HttpError::parsing("[fetch_size] must be a non-negative integer")
    })?;
    if size == 0 {
        return Err(HttpError::bad_request(
            "[fetch_size] must be greater than zero",
        ));
    }
    Ok(Some(size))
}

fn check_format(context: &RouteContext<'_>) -> Result<(), HttpError> {
    let Some(format) = context.query.get("format") else {
        return Ok(());
    };
    if matches!(format, "raw" | "json" | "") {
        return Ok(());
    }
    Err(refusal(
        &format!("sql response format [{format}]"),
        "only the native [raw] schema/datarows envelope is implemented; jdbc and csv \
         serialisation are named boundaries",
    ))
}

fn refusal(construct: &str, detail: &str) -> HttpError {
    HttpError::from(SearchError::SemanticCheck {
        construct: construct.to_string(),
        detail: detail.to_string(),
    })
}
