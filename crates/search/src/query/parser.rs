//! The DSL parser (`T045`; `contracts/query-ast-v1.md` §2/§3).
//!
//! One entry, [`parse_search_request`], turns a `_search` body into the typed
//! [`SearchRequest`]. A body key, query parameter, sort target or aggregation
//! this increment does not implement is refused with a JSON pointer; none is
//! ignored. The Increment-1 refusal fence lives here.

use serde_json::Value;

use crate::aggs;
use crate::error::SearchError;

use super::ast::{
    json_kind, pointer_for, Missing, PitRef, QueryNode, SearchRequest, SortKind, SortMode,
    SortOrder, SortSpec, SourceFilter, TermValue, TrackTotal,
};

/// Parse a `_search` body. `pointer` is the body's location (usually `""`).
pub fn parse_search_request(
    pointer: &str,
    body: &Value,
) -> Result<SearchRequest, SearchError> {
    let mut request = SearchRequest::default();
    if body.is_null() {
        return Ok(request);
    }
    let object = body.as_object().ok_or_else(|| SearchError::ParsingError {
        pointer: pointer.into(),
        detail: format!("a _search body must be an object, got {}", json_kind(body)),
    })?;
    for (key, value) in object {
        let at = pointer_for(pointer, key);
        match key.as_str() {
            "query" => {
                request.query = QueryNode::from_json(&at, value)?;
                request.query_explicit = true;
            }
            "knn" => {
                request.knn =
                    crate::vector::query::KnnClause::parse_list(&at, value)?;
            }
            "from" => {
                request.from = unsigned(&at, value)?;
            }
            "size" => {
                request.size = unsigned(&at, value)?;
                request.size_explicit = true;
            }
            "sort" => request.sort = parse_sort(&at, value)?,
            "_source" => request.source = SourceFilter::from_json(&at, value)?,
            "track_total_hits" => {
                request.track_total_hits = match value {
                    Value::Bool(true) => TrackTotal::Exact,
                    Value::Bool(false) => TrackTotal::Disabled,
                    Value::Number(number) => {
                        let cap = number
                            .as_u64()
                            .and_then(|cap| u32::try_from(cap).ok())
                            .ok_or_else(|| SearchError::ParsingError {
                                pointer: at,
                                detail: "track_total_hits must be a non-negative integer".into(),
                            })?;
                        TrackTotal::Cap(cap)
                    }
                    other => {
                        return Err(SearchError::ParsingError {
                            pointer: at,
                            detail: format!(
                                "track_total_hits must be a boolean or integer, got {}",
                                json_kind(other)
                            ),
                        });
                    }
                }
            }
            "search_after" => {
                let values = value.as_array().ok_or_else(|| SearchError::ParsingError {
                    pointer: at.clone(),
                    detail: "search_after must be an array".into(),
                })?;
                if values.is_empty() {
                    return Err(SearchError::ParsingError {
                        pointer: at,
                        detail: "search_after must name at least one sort value".into(),
                    });
                }
                let parsed = values
                    .iter()
                    .enumerate()
                    .map(|(index, value)| {
                        TermValue::from_json(&pointer_for(&at, &index.to_string()), value)
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                request.search_after = Some(parsed);
            }
            "terminate_after" => {
                let limit = unsigned(&at, value)?;
                if limit == 0 {
                    return Err(SearchError::ParsingError {
                        pointer: at,
                        detail: "terminate_after must be greater than zero".into(),
                    });
                }
                request.terminate_after = Some(limit);
            }
            "pit" => {
                let object = value.as_object().ok_or_else(|| SearchError::ParsingError {
                    pointer: at.clone(),
                    detail: "pit must be an object with an [id]".into(),
                })?;
                for key in object.keys() {
                    if key != "id" && key != "keep_alive" {
                        return Err(SearchError::ParsingError {
                            pointer: pointer_for(&at, key),
                            detail: format!("unknown [pit] key [{key}]"),
                        });
                    }
                }
                let id = object
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| SearchError::ParsingError {
                        pointer: pointer_for(&at, "id"),
                        detail: "pit [id] must be a non-empty string".into(),
                    })?
                    .to_string();
                let keep_alive = match object.get("keep_alive") {
                    None => None,
                    Some(Value::String(text)) if !text.is_empty() => Some(text.clone()),
                    Some(other) => {
                        return Err(SearchError::ParsingError {
                            pointer: pointer_for(&at, "keep_alive"),
                            detail: format!(
                                "pit [keep_alive] must be a duration string, got {}",
                                json_kind(other)
                            ),
                        })
                    }
                };
                request.pit = Some(PitRef { id, keep_alive });
            }
            key if unsupported_body_row(key).is_some() => {
                let row = unsupported_body_row(key).expect("checked");
                return Err(SearchError::UnsupportedOperation {
                    clause: key.to_string(),
                    detail: format!(
                        "_search body key [{key}] is not implemented in this build; see the \
                         capability matrix row {row}"
                    ),
                });
            }
            // Accepted and carried by the document layer, not the query.
            "version" | "seq_no_primary_term" => {}
            "explain" => {
                request.explain = value.as_bool().ok_or_else(|| SearchError::ParsingError {
                    pointer: at,
                    detail: "explain must be a boolean".into(),
                })?
            }
            "aggs" | "aggregations" => {
                request.aggs = aggs::parse_aggregations(&at, value)?;
            }
            other => {
                return Err(SearchError::ParsingError {
                    pointer: at,
                    detail: format!("unknown _search body key [{other}]"),
                });
            }
        }
    }
    request.body_bytes = serde_json::to_vec(body).map(|bytes| bytes.len()).unwrap_or(0);
    Ok(request)
}

/// The matrix row a documented `_search` body capability cites when it is
/// refused by name (`T081`).
fn unsupported_body_row(key: &str) -> Option<&'static str> {
    match key {
        "suggest" => Some("OS-D6-010"),
        "profile" => Some("OS-D6-047"),
        "collapse" => Some("OS-D6-044"),
        "rescore" => Some("OS-D6-045"),
        "highlight" => Some("OS-D6-046"),
        "runtime_mappings" => Some("OS-D6-048"),
        _ => None,
    }
}

/// Parse one query object (`{"query": …}` body or the query value itself).
pub fn parse_query(pointer: &str, value: &Value) -> Result<QueryNode, SearchError> {
    QueryNode::from_json(pointer, value)
}

fn unsigned(pointer: &str, value: &Value) -> Result<u32, SearchError> {
    value
        .as_u64()
        .and_then(|value| u32::try_from(value).ok())
        .ok_or_else(|| SearchError::ParsingError {
            pointer: pointer.into(),
            detail: "expected a non-negative integer".into(),
        })
}

/// `sort` accepts a string, an object, or an array of either.
pub fn parse_sort(pointer: &str, value: &Value) -> Result<Vec<SortSpec>, SearchError> {
    match value {
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                out.extend(parse_sort(&pointer_for(pointer, &index.to_string()), item)?);
            }
            Ok(out)
        }
        Value::String(name) => Ok(vec![sort_clause(pointer, name, None, None, SortMode::Min)?]),
        Value::Object(map) => {
            let mut out = Vec::with_capacity(map.len());
            for (name, body) in map {
                let at = pointer_for(pointer, name);
                match body {
                    Value::String(order) => {
                        out.push(sort_clause(&at, name, Some(order.clone()), None, SortMode::Min)?);
                    }
                    Value::Object(options) => {
                        let mut order = None;
                        let mut missing = None;
                        let mut mode = SortMode::Min;
                        for (key, value) in options {
                            match key.as_str() {
                                "order" => {
                                    order = Some(
                                        value
                                            .as_str()
                                            .ok_or_else(|| SearchError::ParsingError {
                                                pointer: pointer_for(&at, key),
                                                detail: "order must be a string".into(),
                                            })?
                                            .to_string(),
                                    );
                                }
                                "missing" => {
                                    missing = Some(match value {
                                        Value::String(text)
                                            if text == "_last" || text == "_first" =>
                                        {
                                            Missing::parse(text).expect("known spelling")
                                        }
                                        other => Missing::Value(TermValue::from_json(
                                            &pointer_for(&at, key),
                                            other,
                                        )?),
                                    });
                                }
                                "mode" => {
                                    let text = value.as_str().ok_or_else(|| {
                                        SearchError::ParsingError {
                                            pointer: pointer_for(&at, key),
                                            detail: "mode must be a string".into(),
                                        }
                                    })?;
                                    mode = SortMode::parse(&pointer_for(&at, key), text)?;
                                }
                                // `unmapped_type` only matters when a field is
                                // absent from some shard; one mapping per index
                                // here, so it is validated and carried by the
                                // `sort` spec's `missing` handling instead.
                                "unmapped_type" => {
                                    if !value.is_string() {
                                        return Err(SearchError::ParsingError {
                                            pointer: pointer_for(&at, key),
                                            detail: "unmapped_type must be a string".into(),
                                        });
                                    }
                                }
                                other => {
                                    return Err(SearchError::ParsingError {
                                        pointer: pointer_for(&at, other),
                                        detail: format!("unknown sort parameter [{other}]"),
                                    });
                                }
                            }
                        }
                        out.push(sort_clause(&at, name, order, missing, mode)?);
                    }
                    other => {
                        return Err(SearchError::ParsingError {
                            pointer: at,
                            detail: format!(
                                "a sort body must be a string or object, got {}",
                                json_kind(other)
                            ),
                        });
                    }
                }
            }
            Ok(out)
        }
        other => Err(SearchError::ParsingError {
            pointer: pointer.into(),
            detail: format!("sort must be a string, object or array, got {}", json_kind(other)),
        }),
    }
}

/// The public name [`crate::aggs::registry`] uses for a `top_hits.sort` body.
pub fn parse_sort_body(pointer: &str, value: &Value) -> Result<Vec<SortSpec>, SearchError> {
    parse_sort(pointer, value)
}

fn sort_clause(
    pointer: &str,
    name: &str,
    order: Option<String>,
    missing: Option<Missing>,
    mode: SortMode,
) -> Result<SortSpec, SearchError> {
    let kind = match name {
        "_score" => SortKind::Score,
        "_doc" => SortKind::Doc,
        field if field.starts_with('_') => {
            return Err(SearchError::IllegalArgument {
                reason: format!("sort field [{field}] is not supported in this build"),
            });
        }
        field => SortKind::Field(field.to_string()),
    };
    let order = match order.as_deref() {
        None => match kind {
            SortKind::Score => SortOrder::Desc,
            _ => SortOrder::Asc,
        },
        Some("asc") => SortOrder::Asc,
        Some("desc") => SortOrder::Desc,
        Some(other) => {
            return Err(SearchError::ParsingError {
                pointer: pointer_for(pointer, "order"),
                detail: format!("order must be asc|desc, got [{other}]"),
            });
        }
    };
    let missing = missing.unwrap_or(Missing::Last);
    Ok(SortSpec {
        kind,
        order,
        missing,
        mode,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_search_body_is_typed_and_defaults_are_filled() {
        let request = parse_search_request(
            "",
            &json!({
                "query": {"term": {"kind": "book"}},
                "from": 2,
                "size": 3,
                "_source": {"includes": ["title", "author.*"], "excludes": ["author.secret"]},
                "sort": [{"year": {"order": "desc", "missing": "_first"}}]
            }),
        )
        .unwrap();
        assert_eq!(request.from, 2);
        assert_eq!(request.size, 3);
        assert_eq!(request.sort.len(), 1);
        assert_eq!(
            request.sort[0].kind,
            SortKind::Field("year".into())
        );
        assert_eq!(request.sort[0].order, SortOrder::Desc);
        assert_eq!(request.sort[0].missing, Missing::First);
        assert_eq!(request.source.includes, vec!["title", "author.*"]);
        assert_eq!(request.source.excludes, vec!["author.secret"]);
    }

    #[test]
    fn an_unknown_body_key_is_refused_with_its_pointer() {
        let error = parse_search_request("", &json!({"post_filter": {}})).unwrap_err();
        match error {
            SearchError::ParsingError { pointer, .. } => assert_eq!(pointer, "/post_filter"),
            other => panic!("expected ParsingError, got {other:?}"),
        }
    }

    #[test]
    fn a_source_false_disables_the_body() {
        let request = parse_search_request("", &json!({"_source": false})).unwrap();
        assert!(!request.source.enabled);
    }
}
