//! SQL → the one `QueryAst` + aggregation plan (`T175`; `FR-OS-1203`,
//! `FR-OS-1205`, `FR-OS-1207`).
//!
//! The planner produces a [`SearchRequest`] — the exact type
//! [`crate::query::parse_search_request`] produces for a DSL body — plus the
//! projection and the post-aggregation clauses. There is no second executor:
//! SQL, PPL and the DSL all execute through [`crate::query::exec`], and
//! `_explain` renders the same [`SearchRequest`] back as the DSL body
//! (`request_to_dsl`), so a reviewer can diff the two.
//!
//! SQL-only clauses that have no DSL spelling (`HAVING`, an aggregate
//! `ORDER BY` over a metric) are carried on the [`Plan`] and applied to the
//! real aggregation rows after execution; the base query and aggregation tree
//! are unchanged.

use std::collections::BTreeMap;

use serde_json::{json, Map, Value};

use crate::aggs::registry::{Aggregation, BucketOrder, MetricConfig, MetricKind};
use crate::error::SearchError;
use crate::query::{Missing, QueryNode, SearchRequest, SortKind, SortMode, SortOrder, SortSpec};

use super::parser::{
    AggFunc, Having, HavingValue, OrderBy, OrderTarget, SelectItem, SqlQuery,
};

/// The page size a statement without `LIMIT` gets, matching the documented SQL
/// plugin default.
pub const DEFAULT_LIMIT: u64 = 1_000;

/// One planned statement: the shared request plus the SQL-level projection and
/// post-aggregation clauses.
#[derive(Debug, Clone)]
pub struct Plan {
    pub index: String,
    pub select: Vec<SelectItem>,
    pub group_by: Vec<String>,
    pub having: Option<Having>,
    pub order_by: Vec<OrderBy>,
    pub limit: u64,
    pub offset: u64,
    pub request: SearchRequest,
    /// The aggregation body the DSL would need for the same request.
    pub aggs_body: Value,
}

impl Plan {
    /// Whether the statement projects aggregate rows rather than documents.
    pub fn is_aggregate(&self) -> bool {
        !self.group_by.is_empty()
            || self
                .select
                .iter()
                .any(|item| matches!(item, SelectItem::Aggregate { .. }))
    }

    /// The select alias for `(func, field)`, when the projection names it.
    pub fn alias_for(&self, func: AggFunc, field: Option<&str>) -> Option<&str> {
        self.select.iter().find_map(|item| match item {
            SelectItem::Aggregate {
                func: f,
                field: target,
                alias,
            } if *f == func && target.as_deref() == field => Some(alias.as_str()),
            _ => None,
        })
    }
}

/// Plan a parsed statement. `extra` is the request-level `filter` body, which
/// the SQL plugin applies on top of `WHERE`; it is lowered through the same DSL
/// parser and combined with `must`.
pub fn plan(query: &SqlQuery, extra: Option<&QueryNode>) -> Result<Plan, SearchError> {
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT);
    let offset = query.offset;
    let mut query_node = match &query.filter {
        Some(filter) => filter.to_query(),
        None => QueryNode::match_all(),
    };
    if let Some(extra) = extra {
        query_node = QueryNode::Bool {
            must: vec![query_node, extra.clone()],
            filter: Vec::new(),
            should: Vec::new(),
            must_not: Vec::new(),
            minimum_should_match: None,
            boost: 1.0,
        };
    }

    validate_select(query)?;
    validate_having(query)?;
    validate_group_order(query)?;

    let is_aggregate = !query.group_by.is_empty()
        || query
            .select
            .iter()
            .any(|item| matches!(item, SelectItem::Aggregate { .. }));

    let mut request = SearchRequest {
        query: query_node,
        query_explicit: true,
        ..SearchRequest::default()
    };

    let aggs_body;
    if is_aggregate {
        let page = limit.saturating_add(offset).max(1);
        let aggs = build_aggregations(query, page as u32)?;
        aggs_body = aggregations_to_json(&aggs);
        request.aggs = aggs;
        request.size = 0;
        request.from = 0;
        request.sort = Vec::new();
        request.size_explicit = true;
    } else {
        aggs_body = Value::Null;
        request.size = u32::try_from(limit).unwrap_or(u32::MAX);
        request.size_explicit = true;
        request.from = u32::try_from(offset).unwrap_or(u32::MAX);
        let sort = build_sort(query)?;
        if !sort.is_empty() {
            request.sort = sort;
        }
    }

    Ok(Plan {
        index: query.index.clone(),
        select: query.select.clone(),
        group_by: query.group_by.clone(),
        having: query.having.clone(),
        order_by: query.order_by.clone(),
        limit,
        offset,
        request,
        aggs_body,
    })
}

fn validate_select(query: &SqlQuery) -> Result<(), SearchError> {
    let aggregate = query
        .select
        .iter()
        .any(|item| matches!(item, SelectItem::Aggregate { .. }));
    for item in &query.select {
        if matches!(item, SelectItem::Star) && !query.group_by.is_empty() {
            return Err(SearchError::SemanticCheck {
                construct: "SELECT *".into(),
                detail: "SELECT * cannot be combined with GROUP BY".into(),
            });
        }
        if let SelectItem::Field { field, .. } = item {
            if aggregate && !query.group_by.contains(field) {
                return Err(SearchError::SemanticCheck {
                    construct: format!("field [{field}]"),
                    detail: format!(
                        "a non-aggregated field in an aggregate projection must appear in \
                         GROUP BY; [{field}] does not"
                    ),
                });
            }
        }
    }
    let mut aliases = std::collections::BTreeSet::new();
    for item in &query.select {
        let alias = match item {
            SelectItem::Star => continue,
            SelectItem::Field { alias, .. } | SelectItem::Aggregate { alias, .. } => alias,
        };
        if !aliases.insert(alias.as_str()) {
            return Err(SearchError::SemanticCheck {
                construct: format!("column [{alias}]"),
                detail: "two projection entries share one column name".into(),
            });
        }
    }
    let mut group_keys = std::collections::BTreeSet::new();
    for key in &query.group_by {
        if !group_keys.insert(key.as_str()) {
            return Err(SearchError::SemanticCheck {
                construct: format!("GROUP BY [{key}]"),
                detail: "a group key is repeated".into(),
            });
        }
    }
    Ok(())
}

/// `HAVING` may only reference an aggregate the projection selected or a group
/// key, so the filter never needs a hidden second aggregation.
fn validate_having(query: &SqlQuery) -> Result<(), SearchError> {
    let Some(having) = &query.having else {
        return Ok(());
    };
    fn walk(having: &Having, check: &mut impl FnMut(&HavingValue, usize) -> Result<(), SearchError>) -> Result<(), SearchError> {
        match having {
            Having::And(items) | Having::Or(items) => {
                for item in items {
                    walk(item, check)?;
                }
                Ok(())
            }
            Having::Not(inner) => walk(inner, check),
            Having::Compare {
                left,
                position,
                ..
            } => check(left, *position),
        }
    }
    walk(having, &mut |value, position| {
        match value {
            HavingValue::Group(field) => {
                if query.group_by.contains(field) {
                    Ok(())
                } else {
                    Err(SearchError::SemanticCheck {
                        construct: format!("HAVING field [{field}]"),
                        detail: format!(
                            "at position {position}: [{field}] is not a GROUP BY key"
                        ),
                    })
                }
            }
            HavingValue::Count => {
                if query
                    .select
                    .iter()
                    .any(|item| matches!(item, SelectItem::Aggregate { func: AggFunc::Count, field: None, .. }))
                {
                    Ok(())
                } else {
                    Err(SearchError::SemanticCheck {
                        construct: "HAVING COUNT(*)".into(),
                        detail: format!(
                            "at position {position}: COUNT(*) must also be projected"
                        ),
                    })
                }
            }
            HavingValue::Aggregate { func, field } => {
                if query.select.iter().any(|item| {
                    matches!(
                        item,
                        SelectItem::Aggregate {
                            func: selected,
                            field: Some(selected_field),
                            ..
                        } if selected == func && selected_field == field
                    )
                }) {
                    Ok(())
                } else {
                    Err(SearchError::SemanticCheck {
                        construct: format!("HAVING {}({field})", func.name()),
                        detail: format!(
                            "at position {position}: {}({field}) must also be projected",
                            func.name()
                        ),
                    })
                }
            }
        }
    })
}

/// A group query can order by the outer key, `COUNT(*)`, or a metric; ordering
/// by an inner key or by a plain field would need a second sort pass, so it is
/// refused by name instead of silently reordered.
fn validate_group_order(query: &SqlQuery) -> Result<(), SearchError> {
    if query.group_by.is_empty() {
        return Ok(());
    }
    for order in &query.order_by {
        let target = match &order.target {
            OrderTarget::Field(field) => field.as_str(),
            OrderTarget::Alias(alias) => alias.as_str(),
        };
        let is_outer_key = query.group_by.first().map(String::as_str) == Some(target);
        let is_aggregate = query.select.iter().any(|item| {
            matches!(item, SelectItem::Aggregate { alias, .. } if alias == target)
        });
        if !is_outer_key && !is_aggregate {
            return Err(SearchError::SemanticCheck {
                construct: format!("ORDER BY [{target}]"),
                detail: format!(
                    "at position {}: a GROUP BY result can only be ordered by the outer group \
                     key or a projected aggregate",
                    order.position
                ),
            });
        }
    }
    Ok(())
}

fn build_sort(query: &SqlQuery) -> Result<Vec<SortSpec>, SearchError> {
    let mut sort = Vec::new();
    for order in &query.order_by {
        let field = match &order.target {
            OrderTarget::Field(field) => field.clone(),
            OrderTarget::Alias(alias) => {
                let mut resolved = None;
                for item in &query.select {
                    match item {
                        SelectItem::Field { field, alias: name } if name == alias => {
                            resolved = Some(field.clone());
                        }
                        SelectItem::Aggregate { alias: name, .. } if name == alias => {
                            return Err(SearchError::SemanticCheck {
                                construct: format!("ORDER BY [{alias}]"),
                                detail: format!(
                                    "at position {}: ordering by an aggregate needs GROUP BY",
                                    order.position
                                ),
                            })
                        }
                        _ => {}
                    }
                }
                resolved.ok_or_else(|| SearchError::SemanticCheck {
                    construct: format!("ORDER BY [{alias}]"),
                    detail: format!(
                        "at position {}: [{alias}] is not a projected field",
                        order.position
                    ),
                })?
            }
        };
        let order = if order.desc {
            SortOrder::Desc
        } else {
            SortOrder::Asc
        };
        sort.push(SortSpec {
            kind: if field == "_score" {
                SortKind::Score
            } else {
                SortKind::Field(field)
            },
            order,
            missing: Missing::Last,
            mode: SortMode::Min,
        });
    }
    Ok(sort)
}

fn build_aggregations(query: &SqlQuery, page: u32) -> Result<BTreeMap<String, Aggregation>, SearchError> {
    let metrics = metric_aggs(query);
    if query.group_by.is_empty() {
        return Ok(metrics);
    }
    // `ORDER BY` lowers onto the outermost `terms` order, so a group query can
    // be paged without sorting its rows after the fact.
    let order = group_order(query);
    let mut sub = metrics;
    for (index, field) in query.group_by.iter().enumerate().rev() {
        let mut aggs = BTreeMap::new();
        aggs.insert(
            format!("group_{index}"),
            Aggregation::Terms {
                field: field.clone(),
                size: page,
                shard_size: None,
                min_doc_count: 1,
                order: if index == 0 {
                    order.clone()
                } else {
                    vec![BucketOrder::CountDesc]
                },
                missing: None,
                aggs: sub,
            },
        );
        sub = aggs;
    }
    Ok(sub)
}

fn group_order(query: &SqlQuery) -> Vec<BucketOrder> {
    let Some(order) = query.order_by.first() else {
        return vec![BucketOrder::CountDesc];
    };
    let target = match &order.target {
        OrderTarget::Field(field) => field.as_str(),
        OrderTarget::Alias(alias) => alias.as_str(),
    };
    if query.group_by.first().map(String::as_str) == Some(target) {
        return vec![if order.desc {
            BucketOrder::KeyDesc
        } else {
            BucketOrder::KeyAsc
        }];
    }
    for item in &query.select {
        if let SelectItem::Aggregate { func, alias, .. } = item {
            if alias == target {
                if *func == AggFunc::Count && query.group_by.len() == 1 {
                    // `COUNT(*)` is the bucket's own `doc_count`.
                    return vec![if order.desc {
                        BucketOrder::CountDesc
                    } else {
                        BucketOrder::CountAsc
                    }];
                }
                return vec![BucketOrder::SubAgg {
                    path: vec![alias.clone()],
                    desc: order.desc,
                }];
            }
        }
    }
    vec![BucketOrder::CountDesc]
}

fn metric_aggs(query: &SqlQuery) -> BTreeMap<String, Aggregation> {
    let mut aggs = BTreeMap::new();
    for item in &query.select {
        let SelectItem::Aggregate { func, field, alias } = item else {
            continue;
        };
        // `COUNT(*)` is `doc_count` for a bucket and `hits.total` without one.
        let Some(field) = field else { continue };
        let kind = match func {
            AggFunc::Count => MetricKind::ValueCount,
            AggFunc::Sum => MetricKind::Sum,
            AggFunc::Avg => MetricKind::Avg,
            AggFunc::Min => MetricKind::Min,
            AggFunc::Max => MetricKind::Max,
        };
        aggs.insert(
            alias.clone(),
            Aggregation::Metric {
                kind,
                field: Some(field.clone()),
                config: MetricConfig::default(),
            },
        );
    }
    aggs
}

/// Render the aggregation tree as the DSL body the same request needs.
pub fn aggregations_to_json(aggs: &BTreeMap<String, Aggregation>) -> Value {
    let mut out = Map::new();
    for (name, agg) in aggs {
        out.insert(name.clone(), aggregation_json(name, agg));
    }
    Value::Object(out)
}

fn aggregation_json(name: &str, agg: &Aggregation) -> Value {
    match agg {
        Aggregation::Terms {
            field,
            size,
            min_doc_count,
            order,
            aggs,
            ..
        } => {
            let mut body = Map::new();
            body.insert("field".into(), json!(field));
            body.insert("size".into(), json!(size));
            if *min_doc_count != 1 {
                body.insert("min_doc_count".into(), json!(min_doc_count));
            }
            if !order.is_empty() {
                body.insert(
                    "order".into(),
                    Value::Array(order.iter().map(|order| order_json(order)).collect()),
                );
            }
            if !aggs.is_empty() {
                body.insert("aggs".into(), aggregations_to_json(aggs));
            }
            json!({ "terms": Value::Object(body) })
        }
        Aggregation::Metric { kind, field, .. } => {
            let name = match kind {
                MetricKind::ValueCount => "value_count",
                MetricKind::Sum => "sum",
                MetricKind::Avg => "avg",
                MetricKind::Min => "min",
                MetricKind::Max => "max",
                other => {
                    return json!({ "unsupported_metric": format!("{other:?}"), "aggregation": name })
                }
            };
            json!({ name: { "field": field } })
        }
        _ => json!({ "unsupported_aggregation": name }),
    }
}

fn order_json(order: &BucketOrder) -> Value {
    match order {
        BucketOrder::CountAsc => json!({ "_count": "asc" }),
        BucketOrder::CountDesc => json!({ "_count": "desc" }),
        BucketOrder::KeyAsc => json!({ "_key": "asc" }),
        BucketOrder::KeyDesc => json!({ "_key": "desc" }),
        BucketOrder::SubAgg { path, desc } => {
            let name = path.join(".");
            json!({ name: if *desc { "desc" } else { "asc" } })
        }
    }
}

/// Render the planned [`SearchRequest`] as the DSL body the client would send.
///
/// This is what `_explain` returns: the same `query`, `sort`, `from`, `size`
/// and `aggs` the DSL path would build, never a source-text echo
/// (`FR-OS-1207`).
pub fn request_to_dsl(plan: &Plan) -> Value {
    let mut body = Map::new();
    body.insert("query".into(), plan.request.query.to_json());
    if !plan.request.aggs.is_empty() {
        body.insert("aggs".into(), plan.aggs_body.clone());
    }
    body.insert("from".into(), json!(plan.request.from));
    body.insert("size".into(), json!(plan.request.size));
    if !plan.request.sort.is_empty() {
        body.insert(
            "sort".into(),
            Value::Array(plan.request.sort.iter().map(sort_json).collect()),
        );
    }
    if let Some(having) = &plan.having {
        body.insert("having".into(), having_json(having));
    }
    Value::Object(body)
}

fn sort_json(spec: &SortSpec) -> Value {
    let order = match spec.order {
        SortOrder::Asc => "asc",
        SortOrder::Desc => "desc",
    };
    match &spec.kind {
        SortKind::Score => json!({ "_score": order }),
        SortKind::Doc => json!({ "_doc": order }),
        SortKind::Field(field) => json!({ field: { "order": order } }),
    }
}

fn having_json(having: &Having) -> Value {
    match having {
        Having::And(items) => json!({ "and": items.iter().map(having_json).collect::<Vec<_>>() }),
        Having::Or(items) => json!({ "or": items.iter().map(having_json).collect::<Vec<_>>() }),
        Having::Not(inner) => json!({ "not": having_json(inner) }),
        Having::Compare {
            left,
            op,
            right,
            position,
        } => {
            let target = match left {
                HavingValue::Count => "count(*)".to_string(),
                HavingValue::Aggregate { func, field } => format!("{}({field})", func.name()),
                HavingValue::Group(field) => field.clone(),
            };
            json!({
                "compare": {
                    "left": target,
                    "op": op.symbol(),
                    "right": right,
                    "position": position,
                }
            })
        }
    }
}

/// The DSL body for the same statement, wrapped in the documented `_explain`
/// envelope (`{"root": …}`).
pub fn explain(plan: &Plan) -> Value {
    json!({ "root": request_to_dsl(plan) })
}

#[cfg(test)]
mod tests {
    use super::super::parser::parse_sql;
    use super::*;

    #[test]
    fn a_simple_select_plans_the_same_request_as_the_dsl() {
        let query = parse_sql(
            "SELECT * FROM logs WHERE level = 'error' ORDER BY bytes DESC LIMIT 3",
        )
        .expect("parses");
        let plan = plan(&query, None).expect("plans");
        assert_eq!(plan.request.size, 3);
        assert_eq!(plan.request.from, 0);
        let dsl = request_to_dsl(&plan);
        let expected =
            crate::query::parse_query("", &json!({"term": {"level": "error"}})).expect("dsl");
        assert_eq!(dsl["query"], expected.to_json());
        assert_eq!(dsl["size"], 3);
        assert_eq!(dsl["sort"][0]["bytes"]["order"], "desc");
    }

    #[test]
    fn a_group_by_plans_terms_plus_the_metric() {
        let query =
            parse_sql("SELECT host, COUNT(*) AS c FROM logs GROUP BY host").expect("parses");
        let plan = plan(&query, None).expect("plans");
        assert!(plan.is_aggregate());
        assert_eq!(plan.aggs_body["group_0"]["terms"]["field"], "host");
        assert_eq!(plan.aggs_body["group_0"]["terms"]["size"], 1_000);
        assert!(plan.aggs_body["group_0"]["terms"].get("aggs").is_none());
    }

    #[test]
    fn having_over_an_unprojected_aggregate_is_refused_by_name() {
        let query = parse_sql(
            "SELECT host FROM logs GROUP BY host HAVING SUM(bytes) > 1",
        )
        .expect("parses");
        let error = plan(&query, None).expect_err("refused");
        assert_eq!(error.code(), "SemanticCheckException");
        assert!(error.to_string().contains("sum(bytes)"), "{error}");
    }
}
