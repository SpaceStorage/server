//! `POST /_reindex` — a real copy of documents between indices (`T168`, `T243`;
//! `FR-OS-210`).
//!
//! The source is read through the same `_search` executor the DSL uses, and
//! each document is written through [`IndexEngine::index_document_raw`], so the
//! destination's `?pipeline` / `default_pipeline` and `date_index_name` behave
//! exactly as they do for a direct write. Bounded by `max_docs`; the response
//! counts are the operations actually performed.
//!
//! `script` runs in the bounded `update` context, `slices` partitions the one
//! bounded source page deterministically, and `version_type=external|external_gte`
//! copies the source hit's version. `remote`, `slices=auto` and an oversized
//! slice count are refused by name: this build has no cross-cluster source and
//! one bounded source page.

use std::time::Instant;

use serde_json::{json, Map, Value};

use crate::error::SearchError;
use crate::index::{IndexEngine, OpType, RefreshPolicy, VersionType, WriteParams};
use crate::query::parse_search_request;
use crate::script::{Script, ScriptContext, ScriptScope};

use super::document::deep_merge;

/// The default number of source documents one reindex reads.
const DEFAULT_SIZE: u32 = 1000;
/// The most slices one bounded reindex request may declare.
const MAX_SLICES: u64 = 8;

/// One document copy that failed, in the documented `failures` shape.
fn failure(id: &str, status: u16, error: &SearchError) -> Value {
    json!({
        "_id": id,
        "status": status,
        "error": { "type": error.code(), "reason": error.to_string() },
    })
}

impl IndexEngine {
    /// `POST /_reindex`.
    pub async fn reindex(&self, body: &Value) -> Result<Value, SearchError> {
        let started = Instant::now();
        let object = body.as_object().ok_or_else(|| SearchError::IllegalArgument {
            reason: "a _reindex body must be an object".into(),
        })?;
        for key in object.keys() {
            if !matches!(
                key.as_str(),
                "source"
                    | "dest"
                    | "max_docs"
                    | "conflicts"
                    | "refresh"
                    | "script"
                    | "slices"
                    | "version_type"
            ) {
                return Err(SearchError::UnsupportedOperation {
                    clause: format!("reindex_{key}"),
                    detail: format!(
                        "_reindex does not support [{key}] in this build; it is a named \
                         boundary"
                    ),
                });
            }
        }
        let source = object.get("source").ok_or_else(|| SearchError::IllegalArgument {
            reason: "_reindex needs [source]".into(),
        })?;
        let dest = object.get("dest").ok_or_else(|| SearchError::IllegalArgument {
            reason: "_reindex needs [dest]".into(),
        })?;
        let source_index = source
            .get("index")
            .and_then(Value::as_str)
            .ok_or_else(|| SearchError::IllegalArgument {
                reason: "_reindex [source.index] is required".into(),
            })?;
        let dest_index = dest
            .get("index")
            .and_then(Value::as_str)
            .ok_or_else(|| SearchError::IllegalArgument {
                reason: "_reindex [dest.index] is required".into(),
            })?;
        for key in source.as_object().map(|map| map.keys()).into_iter().flatten() {
            if !matches!(key.as_str(), "index" | "query" | "size" | "_source" | "sort") {
                return Err(SearchError::UnsupportedOperation {
                    clause: format!("reindex_source_{key}"),
                    detail: format!("_reindex [source.{key}] is a named boundary"),
                });
            }
        }
        let pipeline = dest.get("pipeline").and_then(Value::as_str);
        let op_type = match dest.get("op_type").and_then(Value::as_str) {
            Some("create") => OpType::Create,
            Some("index") | None => OpType::Index,
            Some(other) => {
                return Err(SearchError::IllegalArgument {
                    reason: format!("_reindex [dest.op_type] [{other}] is not index|create"),
                })
            }
        };
        let slices = match object.get("slices") {
            None => 1u64,
            Some(Value::String(text)) if text == "auto" => {
                return Err(SearchError::UnsupportedOperation {
                    clause: "reindex_slices_auto".into(),
                    detail: "[slices=auto] needs a shard-aware reader; this build copies one \
                             bounded source page and accepts a fixed 1..=8 slices"
                        .into(),
                })
            }
            Some(Value::Number(number)) => number.as_u64().ok_or_else(|| {
                SearchError::IllegalArgument {
                    reason: "_reindex [slices] must be a positive integer or [auto]".into(),
                }
            })?,
            Some(_) => {
                return Err(SearchError::IllegalArgument {
                    reason: "_reindex [slices] must be a positive integer or [auto]".into(),
                })
            }
        };
        if slices == 0 || slices > MAX_SLICES {
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "_reindex [slices] is [{slices}] but one request copies at most \
                     [{MAX_SLICES}] slices"
                ),
            });
        }
        let version_type = match object.get("version_type").and_then(Value::as_str) {
            None | Some("internal") => VersionType::Internal,
            Some("external") => VersionType::External,
            Some("external_gte") => VersionType::ExternalGte,
            Some(other) => {
                return Err(SearchError::IllegalArgument {
                    reason: format!(
                        "_reindex [version_type] [{other}] is not internal|external|external_gte"
                    ),
                })
            }
        };
        let abort_on_conflict = match object.get("conflicts").and_then(Value::as_str) {
            None | Some("abort") => true,
            Some("proceed") => false,
            Some(other) => {
                return Err(SearchError::IllegalArgument {
                    reason: format!("_reindex [conflicts] [{other}] is not abort|proceed"),
                })
            }
        };
        let script = match object.get("script") {
            Some(body) => Some(Script::from_json(body, "/script", ScriptContext::Update)?),
            None => None,
        };
        let script_params = object
            .get("script")
            .and_then(|body| body.get("params"))
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()));

        let mut request_body = json!({
            "size": source.get("size").and_then(Value::as_u64).unwrap_or(DEFAULT_SIZE as u64),
        });
        {
            let map = request_body.as_object_mut().expect("object");
            for key in ["query", "_source", "sort"] {
                if let Some(value) = source.get(key) {
                    map.insert(key.into(), value.clone());
                }
            }
        }
        let request = parse_search_request("", &request_body)?;
        let source_index = self.resolve_search_target(source_index)?;
        let dest_index = self.resolve_write_target(dest_index)?;
        let response = self.search(&source_index, &request)?;
        let max_docs = object
            .get("max_docs")
            .and_then(Value::as_u64)
            .map(|limit| limit as usize)
            .unwrap_or(usize::MAX);
        let refresh = match object.get("refresh").and_then(Value::as_bool) {
            Some(true) => RefreshPolicy::True,
            _ => RefreshPolicy::False,
        };

        let mut created = 0u64;
        let mut updated = 0u64;
        let mut noops = 0u64;
        let mut conflicts = 0u64;
        let mut failures = Vec::new();
        let mut total = 0u64;
        let mut aborted = false;
        // A deterministic slice partition of the one bounded source page. The
        // document id decides the slice, so two requests with the same source
        // page and the same `slices` copy the same ids in the same slice.
        for slice in 0..slices {
            if aborted {
                break;
            }
            for hit in response.hits.iter().filter(|hit| {
                slices == 1
                    || super::fnv1a64(hit.id.as_bytes(), 0xcbf2_9ce4_8422_2325) % slices == slice
            }) {
                if total as usize >= max_docs {
                    break;
                }
                total += 1;
                let Some(mut source_doc) = hit.source.clone() else {
                    let error = SearchError::IllegalArgument {
                        reason: "the source document has no _source".into(),
                    };
                    failures.push(failure(&hit.id, 400, &error));
                    if abort_on_conflict {
                        aborted = true;
                        break;
                    }
                    continue;
                };
                if let Some(script) = &script {
                    let ctx = json!({ "_source": source_doc, "_index": dest_index });
                    let doc_view = crate::script::doc_view(&source_doc);
                    let scope = ScriptScope {
                        ctx: Some(&ctx),
                        params: Some(&script_params),
                        doc: Some(&doc_view),
                        ..ScriptScope::default()
                    };
                    match script.run(&scope) {
                        Ok(Value::Null) => {}
                        Ok(Value::Object(patch)) => {
                            if let Value::Object(target) = &mut source_doc {
                                deep_merge(target, &patch);
                            } else {
                                let error = SearchError::IllegalArgument {
                                    reason: "the source _source is not an object".into(),
                                };
                                failures.push(failure(&hit.id, 400, &error));
                                if abort_on_conflict {
                                    aborted = true;
                                    break;
                                }
                                continue;
                            }
                        }
                        Ok(other) => {
                            let error = SearchError::IllegalArgument {
                                reason: format!(
                                    "a reindex script must return an object patch or null, got \
                                     [{}]",
                                    other
                                ),
                            };
                            failures.push(failure(&hit.id, 400, &error));
                            if abort_on_conflict {
                                aborted = true;
                                break;
                            }
                            continue;
                        }
                        Err(error) => {
                            let status = error.http_status();
                            failures.push(failure(&hit.id, status, &error));
                            if abort_on_conflict {
                                aborted = true;
                                break;
                            }
                            continue;
                        }
                    }
                }
                let params = WriteParams {
                    op_type,
                    refresh,
                    pipeline: pipeline.map(str::to_string),
                    version_type: Some(version_type),
                    version: match version_type {
                        VersionType::Internal => None,
                        VersionType::External | VersionType::ExternalGte => Some(hit.version),
                    },
                    ..WriteParams::default()
                };
                let raw = serde_json::to_vec(&source_doc).map_err(|error| {
                    SearchError::IllegalArgument {
                        reason: format!("the reindexed document does not serialize: {error}"),
                    }
                })?;
                match self
                    .index_document_raw(&dest_index, Some(&hit.id), &source_doc, &raw, &params)
                    .await
                {
                    Ok(result) => match result.result {
                        "created" => created += 1,
                        "noop" => noops += 1,
                        _ => updated += 1,
                    },
                    Err(error) => {
                        if matches!(error, SearchError::VersionConflict { .. }) {
                            conflicts += 1;
                        }
                        let status = error.http_status();
                        failures.push(failure(&hit.id, status, &error));
                        if abort_on_conflict {
                            aborted = true;
                            break;
                        }
                    }
                }
            }
        }

        Ok(json!({
            "took": started.elapsed().as_millis() as u64,
            "timed_out": false,
            "total": total,
            "created": created,
            "updated": updated,
            "deleted": 0,
            "batches": if total == 0 { 0 } else { slices.min(total) },
            "version_conflicts": conflicts,
            "noops": noops,
            "retries": { "bulk": 0, "search": 0 },
            "throttled_millis": 0,
            "requests_per_second": -1.0,
            "throttled_until_millis": 0,
            "failures": failures,
        }))
    }
}
