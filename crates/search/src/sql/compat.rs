//! The SQL/PPL response envelope and cursor registry (`T178`; `FR-OS-1207`,
//! `FR-OS-1209`).
//!
//! Rows come from the real [`SearchResponse`] the DSL path produces: stored
//! fields for a document projection, `buckets`/metric values for an
//! aggregation projection. Nothing here re-runs a query, so SQL and PPL cannot
//! drift from the DSL.
//!
//! A cursor is a bounded, expiring handle to the next page of the *same*
//! statement. `_sql/close` removes it; an unknown or expired cursor is refused
//! by name (`FR-OS-1203`), never silently restarted from the first page.

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::error::SearchError;
use crate::query::{SearchResponse, TermValue};

use super::parser::{AggFunc, Having, HavingValue, SelectItem};
use super::planner::Plan;

/// How long a cursor stays usable (`sql.cursor.keep_alive`).
pub const CURSOR_TTL: Duration = Duration::from_secs(60);
/// The most open cursors one process keeps; a new cursor past this is refused
/// rather than growing without bound.
pub const MAX_CURSORS: usize = 1_024;

/// One page of rows plus the totals the envelope reports.
#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    pub schema: Vec<Value>,
    pub rows: Vec<Vec<Value>>,
    pub total: u64,
}

/// Build the documented `schema`/`datarows`/`total`/`size` envelope.
pub fn envelope(plan: &Plan, page: &Page, cursor: Option<&str>) -> Value {
    let mut body = json!({
        "schema": page.schema,
        "datarows": page.rows,
        "total": page.total,
        "size": page.rows.len(),
        "status": 200,
    });
    if let Some(cursor) = cursor {
        body.as_object_mut()
            .expect("object")
            .insert("cursor".into(), json!(cursor));
    }
    let _ = plan;
    body
}

/// Project one search response onto the planned rows.
pub fn page(plan: &Plan, response: &SearchResponse) -> Result<Page, SearchError> {
    if plan.is_aggregate() {
        aggregate_page(plan, response)
    } else {
        document_page(plan, response)
    }
}

fn document_page(plan: &Plan, response: &SearchResponse) -> Result<Page, SearchError> {
    // `SELECT *` has no static column list; the columns are the union of the
    // returned documents' top-level keys, in a stable order.
    let star_columns: Vec<String> = if plan
        .select
        .iter()
        .any(|item| matches!(item, SelectItem::Star))
    {
        let mut keys: Vec<String> = response
            .hits
            .iter()
            .filter_map(|hit| hit.source.as_ref())
            .filter_map(Value::as_object)
            .flat_map(|object| object.keys().cloned())
            .collect();
        keys.sort();
        keys.dedup();
        keys
    } else {
        Vec::new()
    };

    let mut rows = Vec::with_capacity(response.hits.len());
    for hit in &response.hits {
        let source = hit.source.as_ref().unwrap_or(&Value::Null);
        let mut row = Vec::new();
        for item in &plan.select {
            match item {
                SelectItem::Star => {
                    for column in &star_columns {
                        row.push(lookup(source, column).unwrap_or(Value::Null));
                    }
                }
                SelectItem::Field { field, .. } => {
                    row.push(lookup(source, field).unwrap_or(Value::Null));
                }
                SelectItem::Aggregate { .. } => {
                    return Err(SearchError::SemanticCheck {
                        construct: "aggregate in a document projection".into(),
                        detail: "an aggregate projection needs the aggregation plan".into(),
                    })
                }
            }
        }
        rows.push(row);
    }

    let schema = if star_columns.is_empty() {
        plan.select
            .iter()
            .filter_map(|item| match item {
                SelectItem::Field { alias, .. } => Some(alias.as_str()),
                SelectItem::Aggregate { alias, .. } => Some(alias.as_str()),
                SelectItem::Star => None,
            })
            .enumerate()
            .map(|(index, name)| schema_column(name, &rows, index))
            .collect()
    } else {
        star_columns
            .iter()
            .enumerate()
            .map(|(index, name)| schema_column(name, &rows, index))
            .collect()
    };

    Ok(Page {
        schema,
        rows,
        total: response.total.value,
    })
}

fn aggregate_page(plan: &Plan, response: &SearchResponse) -> Result<Page, SearchError> {
    let aggregations = response
        .aggregations
        .as_ref()
        .ok_or_else(|| SearchError::IllegalArgument {
            reason: "the aggregation plan produced no result".into(),
        })?;

    let mut rows: Vec<(Vec<Value>, u64)> = Vec::new();
    if plan.group_by.is_empty() {
        // One row over the whole result set.
        let mut row = Vec::new();
        for item in &plan.select {
            match item {
                SelectItem::Aggregate { func, field, .. } => {
                    row.push(metric_value(
                        aggregations,
                        *func,
                        field.as_deref(),
                        None,
                        response.total.value,
                    ));
                }
                SelectItem::Field { .. } | SelectItem::Star => {
                    return Err(SearchError::SemanticCheck {
                        construct: "field in an aggregate projection".into(),
                        detail: "a non-aggregated column needs GROUP BY".into(),
                    })
                }
            }
        }
        rows.push((row, response.total.value));
    } else {
        // The planner nests the group levels: `group_0` holds the outer
        // buckets and each bucket carries `group_{depth+1}`. Collecting starts
        // at the first level, never at the aggregations root.
        let outer = aggregations
            .get("group_0")
            .ok_or_else(|| SearchError::IllegalArgument {
                reason: "the aggregation plan produced no [group_0] level".into(),
            })?;
        let mut keys = Vec::new();
        collect_buckets(plan, outer, 0, &mut keys, &mut rows)?;
    }

    let mut page = Page {
        schema: plan
            .select
            .iter()
            .filter_map(|item| match item {
                SelectItem::Aggregate { alias, .. } => Some(schema_aggregate(alias)),
                SelectItem::Field { alias, .. } => Some(json!({
                    "name": alias,
                    "type": "text",
                })),
                SelectItem::Star => None,
            })
            .collect(),
        rows: Vec::new(),
        total: 0,
    };

    if let Some(having) = &plan.having {
        rows.retain(|(row, doc_count)| evaluate_having(plan, having, row, *doc_count));
    }

    page.total = rows.len() as u64;
    let start = plan.offset as usize;
    let end = start
        .saturating_add(plan.limit as usize)
        .min(rows.len());
    page.rows = rows
        .into_iter()
        .skip(start.min(usize::MAX))
        .take(end.saturating_sub(start))
        .map(|(row, _)| row)
        .collect();
    Ok(page)
}

fn collect_buckets(
    plan: &Plan,
    level: &Value,
    depth: usize,
    keys: &mut Vec<Value>,
    rows: &mut Vec<(Vec<Value>, u64)>,
) -> Result<(), SearchError> {
    let Some(buckets) = level.get("buckets").and_then(Value::as_array) else {
        return Ok(());
    };
    for bucket in buckets {
        let key = bucket.get("key").cloned().unwrap_or(Value::Null);
        keys.push(key);
        if depth + 1 < plan.group_by.len() {
            let next = bucket
                .get(format!("group_{}", depth + 1))
                .ok_or_else(|| SearchError::IllegalArgument {
                    reason: format!(
                        "the aggregation result has no [group_{}] level",
                        depth + 1
                    ),
                })?;
            collect_buckets(plan, next, depth + 1, keys, rows)?;
        } else {
            let doc_count = bucket
                .get("doc_count")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let mut row = Vec::with_capacity(plan.select.len());
            for item in &plan.select {
                match item {
                    SelectItem::Field { field, .. } => {
                        let index = plan
                            .group_by
                            .iter()
                            .position(|key| key == field)
                            .ok_or_else(|| SearchError::IllegalArgument {
                                reason: format!(
                                    "the projection names [{field}] but no group key provides it"
                                ),
                            })?;
                        row.push(keys.get(index).cloned().unwrap_or(Value::Null));
                    }
                    SelectItem::Aggregate { func, field, .. } => row.push(metric_value(
                        bucket,
                        *func,
                        field.as_deref(),
                        plan.alias_for(*func, field.as_deref()),
                        doc_count,
                    )),
                    SelectItem::Star => {}
                }
            }
            rows.push((row, doc_count));
        }
        keys.pop();
    }
    Ok(())
}

fn metric_value(
    node: &Value,
    func: AggFunc,
    field: Option<&str>,
    alias: Option<&str>,
    doc_count: u64,
) -> Value {
    if func == AggFunc::Count && field.is_none() {
        return json!(doc_count);
    }
    let Some(alias) = alias else {
        return Value::Null;
    };
    node.get(alias)
        .and_then(|value| value.get("value"))
        .cloned()
        .unwrap_or(Value::Null)
}

fn schema_aggregate(alias: &str) -> Value {
    json!({ "name": alias, "type": "double" })
}

fn schema_column(name: &str, rows: &[Vec<Value>], index: usize) -> Value {
    let ty = rows
        .iter()
        .filter_map(|row| row.get(index))
        .find(|value| !value.is_null())
        .map(type_name)
        .unwrap_or("text");
    json!({ "name": name, "type": ty })
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Bool(_) => "boolean",
        Value::Number(number) if number.is_i64() || number.is_u64() => "long",
        Value::Number(_) => "double",
        Value::String(_) => "text",
        _ => "text",
    }
}

fn lookup(source: &Value, path: &str) -> Option<Value> {
    let mut current = source;
    for segment in path.split('.') {
        current = current.get(segment)?;
    }
    Some(current.clone())
}

fn evaluate_having(
    plan: &Plan,
    having: &Having,
    row: &[Value],
    doc_count: u64,
) -> bool {
    match having {
        Having::And(items) => items
            .iter()
            .all(|item| evaluate_having(plan, item, row, doc_count)),
        Having::Or(items) => items
            .iter()
            .any(|item| evaluate_having(plan, item, row, doc_count)),
        Having::Not(inner) => !evaluate_having(plan, inner, row, doc_count),
        Having::Compare { left, op, right, .. } => {
            let Some(value) = having_value(plan, left, row, doc_count) else {
                return false;
            };
            match op {
                super::parser::CmpOp::Eq => (value - right).abs() < f64::EPSILON,
                super::parser::CmpOp::Ne => (value - right).abs() >= f64::EPSILON,
                super::parser::CmpOp::Lt => value < *right,
                super::parser::CmpOp::Lte => value <= *right,
                super::parser::CmpOp::Gt => value > *right,
                super::parser::CmpOp::Gte => value >= *right,
            }
        }
    }
}

fn having_value(
    plan: &Plan,
    value: &HavingValue,
    row: &[Value],
    doc_count: u64,
) -> Option<f64> {
    match value {
        HavingValue::Count => Some(doc_count as f64),
        HavingValue::Group(field) => {
            let index = plan.group_by.iter().position(|key| key == field)?;
            row.get(index).and_then(json_number)
        }
        HavingValue::Aggregate { func, field } => {
            let alias = plan.alias_for(*func, Some(field))?;
            let index = plan.select.iter().position(|item| match item {
                SelectItem::Aggregate { alias: name, .. } => name == alias,
                _ => false,
            })?;
            row.get(index).and_then(json_number)
        }
    }
}

fn json_number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.parse().ok(),
        _ => None,
    }
}

/// The value a `filter` request member lowers to. Kept here so the route never
/// builds a second query tree.
pub fn term_from_json(value: &Value) -> Option<TermValue> {
    TermValue::from_json("", value).ok()
}

// ---------------------------------------------------------------------------
// Cursor registry
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct CursorState {
    pub namespace: String,
    pub source: String,
    pub next_from: u64,
    /// The page size the statement was opened with.
    pub page_size: u64,
    /// The request-level `filter` body, re-lowered on the next page.
    pub filter: Option<Value>,
    pub expires_at: Instant,
}

fn cursors() -> &'static Mutex<BTreeMap<String, CursorState>> {
    static CURSORS: OnceLock<Mutex<BTreeMap<String, CursorState>>> = OnceLock::new();
    CURSORS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// Register the next page of `source` and return its cursor id.
pub fn open_cursor(
    namespace: &str,
    source: &str,
    next_from: u64,
    page_size: u64,
    filter: Option<Value>,
) -> Result<String, SearchError> {
    let now = Instant::now();
    let mut registry = cursors()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    registry.retain(|_, state| state.expires_at > now);
    if registry.len() >= MAX_CURSORS {
        return Err(SearchError::SemanticCheck {
            construct: "sql cursor".into(),
            detail: format!(
                "this node already holds {MAX_CURSORS} open cursors; close one with \
                 POST /_plugins/_sql/close"
            ),
        });
    }
    let id = format!("cursor:{}", uuid::Uuid::new_v4().simple());
    registry.insert(
        id.clone(),
        CursorState {
            namespace: namespace.to_string(),
            source: source.to_string(),
            next_from,
            page_size,
            filter,
            expires_at: now + CURSOR_TTL,
        },
    );
    Ok(id)
}

/// Resolve a cursor for the calling namespace; unknown and expired differ so a
/// client is told which happened.
pub fn take_cursor(id: &str, namespace: &str) -> Result<CursorState, SearchError> {
    let now = Instant::now();
    let mut registry = cursors()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let Some(state) = registry.get(id) else {
        return Err(SearchError::SemanticCheck {
            construct: format!("cursor [{id}]"),
            detail: "the cursor is closed; it was never opened or `_sql/close` removed it".into(),
        });
    };
    if state.namespace != namespace {
        return Err(SearchError::SemanticCheck {
            construct: format!("cursor [{id}]"),
            detail: "the cursor belongs to another namespace".into(),
        });
    }
    if state.expires_at <= now {
        registry.remove(id);
        return Err(SearchError::SemanticCheck {
            construct: format!("cursor [{id}]"),
            detail: format!(
                "the cursor expired (the TTL is {} seconds); re-run the statement",
                CURSOR_TTL.as_secs()
            ),
        });
    }
    Ok(state.clone())
}

/// Advance a cursor's offset after a page.
pub fn advance_cursor(id: &str, next_from: u64) {
    let mut registry = cursors()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    if let Some(state) = registry.get_mut(id) {
        state.next_from = next_from;
        state.expires_at = Instant::now() + CURSOR_TTL;
    }
}

/// `POST /_plugins/_sql/close` — remove the cursor; unknown ids are refused.
pub fn close_cursor(id: &str, namespace: &str) -> Result<(), SearchError> {
    let mut registry = cursors()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    match registry.get(id) {
        Some(state) if state.namespace == namespace => {
            registry.remove(id);
            Ok(())
        }
        Some(_) => Err(SearchError::SemanticCheck {
            construct: format!("cursor [{id}]"),
            detail: "the cursor belongs to another namespace".into(),
        }),
        None => Err(SearchError::SemanticCheck {
            construct: format!("cursor [{id}]"),
            detail: "the cursor is already closed or has expired".into(),
        }),
    }
}

/// The `_sql/close` success body.
pub fn closed() -> Value {
    json!({ "succeeded": true })
}

/// A JSON object with the keys the SQL plugin's `columns`/`rows` helpers use;
/// retained for `filter` bodies so the route can hand a DSL clause to the
/// planner.
pub fn dsl_member(body: &Value, name: &str) -> Option<Value> {
    body.as_object().and_then(|object| object.get(name)).cloned()
}

/// Render a value as a JSON object member, keeping `null` (never dropping the
/// column).
pub fn row_object(names: &[String], row: &[Value]) -> Map<String, Value> {
    let mut object = Map::new();
    for (index, name) in names.iter().enumerate() {
        object.insert(name.clone(), row.get(index).cloned().unwrap_or(Value::Null));
    }
    object
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::parser::parse_sql;
    use crate::sql::planner::plan;

    #[test]
    fn a_document_projection_keeps_every_selected_column() {
        let query = parse_sql("SELECT title, missing FROM logs").expect("parses");
        let plan = plan(&query, None).expect("plans");
        let response = SearchResponse {
            took_ms: 0,
            timed_out: false,
            terminated_early: false,
            shards: crate::query::ShardsInfo {
                total: 1,
                successful: 1,
                skipped: 0,
                failed: 0,
                failures: Vec::new(),
            },
            total: crate::query::TotalHits {
                value: 1,
                relation: "eq",
            },
            max_score: None,
            hits: vec![crate::query::SearchHit {
                index: "logs".into(),
                id: "1".into(),
                score: None,
                source: Some(json!({"title": "a"})),
                version: 1,
                seq_no: 0,
                primary_term: 1,
                sort: Vec::new(),
                explanation: None,
            }],
            aggregations: None,
            scroll_id: None,
            pit_id: None,
        };
        let page = page(&plan, &response).expect("page");
        assert_eq!(page.rows, vec![vec![json!("a"), Value::Null]]);
        assert_eq!(page.total, 1);
    }

    #[test]
    fn a_cursor_is_namespace_scoped_and_expires_on_close() {
        let id = open_cursor("ns-a", "SELECT * FROM logs", 10, 5, None).expect("open");
        assert!(take_cursor(&id, "ns-a").is_ok());
        assert!(take_cursor(&id, "ns-b").is_err());
        close_cursor(&id, "ns-a").expect("close");
        assert!(take_cursor(&id, "ns-a").is_err());
    }
}
