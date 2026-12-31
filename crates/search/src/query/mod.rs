//! The one typed query AST and its executor — Increment 1 step 9.
//!
//! Owned by `T044`–`T050`: [`QueryNode`] for the Inc-1 node set, the DSL parser
//! with JSON-pointer errors, the single executor over postings/doc values/live,
//! BM25 scoring, top-k collection, `_source` filtering on read, and the
//! `_search` envelope (`took`, `timed_out`, `_shards`, `hits.total`,
//! `max_score`). No clause is silently ignored (`contracts/query-ast-v1.md`).

pub mod ast;
pub mod collect;
pub mod exec;
pub mod parser;
pub mod score;
pub mod scroll;
pub mod source;
pub mod string;

use std::time::Instant;

use serde_json::Value;

use crate::analysis::AnalyzerRegistry;
use crate::error::SearchError;
use crate::mapping::IndexMapping;
use crate::store::SegmentSet;

pub use ast::{
    Bound, Missing, Operator, PitRef, QueryNode, SearchRequest, SortKind, SortMode, SortOrder,
    SortSpec, SourceFilter, StringDialect, StringQuery, TermValue, TrackTotal,
};
pub use collect::{OrderedDoc, SearchHit, ID_FIELD, PRIMARY_TERM_FIELD, SEQ_NO_FIELD, VERSION_FIELD};
pub use exec::{DocRef, ExecContext, Matched};
pub use parser::{parse_query, parse_search_request};
pub use score::{Bm25Params, Bm25Parts, Explanation};

/// `hits.total` with its relation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TotalHits {
    pub value: u64,
    pub relation: &'static str,
}

/// `_shards` block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShardsInfo {
    pub total: u32,
    pub successful: u32,
    pub skipped: u32,
    pub failed: u32,
    pub failures: Vec<ShardFailure>,
}

impl Default for ShardsInfo {
    fn default() -> Self {
        Self {
            total: 0,
            successful: 0,
            skipped: 0,
            failed: 0,
            failures: Vec::new(),
        }
    }
}

/// One per-shard failure (`_shards.failures`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShardFailure {
    pub index: String,
    pub shard: u32,
    pub reason: String,
}

/// The `_search` response.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchResponse {
    pub took_ms: u64,
    pub timed_out: bool,
    /// Set when `terminate_after` stopped the scan before the generation ended.
    pub terminated_early: bool,
    pub shards: ShardsInfo,
    pub total: TotalHits,
    pub max_score: Option<f32>,
    pub hits: Vec<SearchHit>,
    pub aggregations: Option<Value>,
    /// Set on a scroll create and on every `_search/scroll` page.
    pub scroll_id: Option<String>,
    /// Set when the request searched a point-in-time.
    pub pit_id: Option<String>,
}

impl SearchResponse {
    /// The documented JSON envelope (`contracts/http-surface-increment1.md` §3).
    pub fn to_json(&self) -> Value {
        let hits: Vec<Value> = self
            .hits
            .iter()
            .map(|hit| {
                let mut body = serde_json::json!({
                    "_index": hit.index,
                    "_id": hit.id,
                    "_score": hit.score,
                    "_version": hit.version,
                    "_seq_no": hit.seq_no,
                    "_primary_term": hit.primary_term,
                });
                if let Some(source) = &hit.source {
                    body.as_object_mut()
                        .expect("object")
                        .insert("_source".into(), source.clone());
                }
                if !hit.sort.is_empty() {
                    body.as_object_mut()
                        .expect("object")
                        .insert("sort".into(), Value::Array(hit.sort.clone()));
                }
                if let Some(explanation) = &hit.explanation {
                    body.as_object_mut().expect("object").insert(
                        "_explanation".into(),
                        explanation.to_json(),
                    );
                }
                body
            })
            .collect();
        let mut body = serde_json::json!({
            "took": self.took_ms,
            "timed_out": self.timed_out,
            "terminated_early": self.terminated_early,
            "_shards": {
                "total": self.shards.total,
                "successful": self.shards.successful,
                "skipped": self.shards.skipped,
                "failed": self.shards.failed,
                "failures": self.shards.failures.iter().map(|failure| serde_json::json!({
                    "index": failure.index,
                    "shard": failure.shard,
                    "reason": failure.reason,
                })).collect::<Vec<_>>(),
            },
            "hits": {
                "total": {"value": self.total.value, "relation": self.total.relation},
                "max_score": self.max_score,
                "hits": hits,
            },
        });
        if let Some(aggregations) = &self.aggregations {
            body.as_object_mut()
                .expect("object")
                .insert("aggregations".into(), aggregations.clone());
        }
        if let Some(scroll_id) = &self.scroll_id {
            body.as_object_mut()
                .expect("object")
                .insert("_scroll_id".into(), Value::String(scroll_id.clone()));
        }
        if let Some(pit_id) = &self.pit_id {
            body.as_object_mut()
                .expect("object")
                .insert("pit_id".into(), Value::String(pit_id.clone()));
        }
        body
    }

    /// Same envelope as [`Self::to_json`], consuming the response so the page's
    /// `_source` values are moved into the response instead of cloned.
    pub fn into_json(self) -> Value {
        let SearchResponse {
            took_ms,
            timed_out,
            terminated_early,
            shards,
            total,
            max_score,
            hits,
            aggregations,
            scroll_id,
            pit_id,
        } = self;
        let hits: Vec<Value> = hits
            .into_iter()
            .map(|hit| {
                let mut body = serde_json::json!({
                    "_index": hit.index,
                    "_id": hit.id,
                    "_score": hit.score,
                    "_version": hit.version,
                    "_seq_no": hit.seq_no,
                    "_primary_term": hit.primary_term,
                });
                if let Some(source) = hit.source {
                    body.as_object_mut()
                        .expect("object")
                        .insert("_source".into(), source);
                }
                if !hit.sort.is_empty() {
                    body.as_object_mut()
                        .expect("object")
                        .insert("sort".into(), Value::Array(hit.sort));
                }
                if let Some(explanation) = hit.explanation {
                    body.as_object_mut().expect("object").insert(
                        "_explanation".into(),
                        explanation.to_json(),
                    );
                }
                body
            })
            .collect();
        let mut body = serde_json::json!({
            "took": took_ms,
            "timed_out": timed_out,
            "terminated_early": terminated_early,
            "_shards": {
                "total": shards.total,
                "successful": shards.successful,
                "skipped": shards.skipped,
                "failed": shards.failed,
                "failures": shards.failures.into_iter().map(|failure| serde_json::json!({
                    "index": failure.index,
                    "shard": failure.shard,
                    "reason": failure.reason,
                })).collect::<Vec<_>>(),
            },
            "hits": {
                "total": {"value": total.value, "relation": total.relation},
                "max_score": max_score,
                "hits": hits,
            },
        });
        if let Some(aggregations) = aggregations {
            body.as_object_mut()
                .expect("object")
                .insert("aggregations".into(), aggregations);
        }
        if let Some(scroll_id) = scroll_id {
            body.as_object_mut()
                .expect("object")
                .insert("_scroll_id".into(), Value::String(scroll_id));
        }
        if let Some(pit_id) = pit_id {
            body.as_object_mut()
                .expect("object")
                .insert("pit_id".into(), Value::String(pit_id));
        }
        body
    }
}

/// Execute one `_search` request over a pinned generation.
///
/// This is the lexical path. A request that carries `knn` clauses must go
/// through [`search_with_knn`], because the native engine pre-pass is
/// asynchronous; here the clauses would have no resolutions and the call is
/// refused instead of silently scoring zero.
#[allow(clippy::too_many_arguments)]
pub fn search(
    set: &SegmentSet,
    index: &str,
    mapping: &IndexMapping,
    registry: &AnalyzerRegistry,
    settings_body: &Value,
    request: &SearchRequest,
    max_result_window: usize,
    breakers: &crate::breaker::BreakerSet,
    max_buckets: usize,
) -> Result<SearchResponse, SearchError> {
    if !request.knn.is_empty() {
        return Err(SearchError::IllegalArgument {
            reason: "a knn request needs the asynchronous engine path \
                     (IndexEngine::search_with_knn)"
                .into(),
        });
    }
    search_inner(
        set,
        index,
        mapping,
        registry,
        settings_body,
        request,
        max_result_window,
        breakers,
        max_buckets,
        None,
    )
}

/// Execute one `_search` request whose `knn` clauses the native engine has
/// already resolved (`T132`/`T135`).
#[allow(clippy::too_many_arguments)]
pub fn search_with_knn(
    set: &SegmentSet,
    index: &str,
    mapping: &IndexMapping,
    registry: &AnalyzerRegistry,
    settings_body: &Value,
    request: &SearchRequest,
    max_result_window: usize,
    breakers: &crate::breaker::BreakerSet,
    max_buckets: usize,
    resolutions: &crate::vector::query::KnnResolutions,
) -> Result<SearchResponse, SearchError> {
    search_inner(
        set,
        index,
        mapping,
        registry,
        settings_body,
        request,
        max_result_window,
        breakers,
        max_buckets,
        Some(resolutions),
    )
}

#[allow(clippy::too_many_arguments)]
fn search_inner(
    set: &SegmentSet,
    index: &str,
    mapping: &IndexMapping,
    registry: &AnalyzerRegistry,
    settings_body: &Value,
    request: &SearchRequest,
    max_result_window: usize,
    breakers: &crate::breaker::BreakerSet,
    max_buckets: usize,
    knn: Option<&crate::vector::query::KnnResolutions>,
) -> Result<SearchResponse, SearchError> {
    let started = Instant::now();
    // A `knn_vector` field has no doc values, so `sort` by it cannot order a
    // page; the documented k-NN ordering is `_score`.
    for spec in &request.sort {
        if let SortKind::Field(name) = &spec.kind {
            if mapping
                .get(name)
                .is_some_and(|mapper| mapper.field_type == crate::mapping::FieldTypeId::KnnVector)
            {
                return Err(SearchError::IllegalArgument {
                    reason: format!(
                        "sort by a knn_vector field [{name}] is not supported; sort by [_score]"
                    ),
                });
            }
        }
    }
    // A pure-k-NN request answers `k` hits unless the client pinned `size`.
    let page_size = match knn {
        Some(_) if !request.size_explicit && !request.knn.is_empty() => {
            let k = knn.expect("checked").k() as usize;
            if k == 0 {
                request.size
            } else {
                k.min(u32::MAX as usize) as u32
            }
        }
        _ => request.size,
    };
    let window = request.from as usize + page_size as usize;
    if window > max_result_window {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "Result window is too large, from + size must be less than or equal to \
                 [{max_result_window}] but was [{window}]"
            ),
        });
    }

    let bm25 = Bm25Params::from_settings(settings_body)?;
    let lexical = request.query.lower_strings(mapping)?;
    let query = match knn {
        Some(_) => crate::vector::hybrid::combine(request, lexical, mapping)?,
        None => lexical,
    };
    let mut context = ExecContext::with_bm25(set, mapping, registry, bm25);
    if let Some(resolutions) = knn {
        context = context.with_knn(resolutions);
    }
    let sort = sort_with_tie_breaker(request);
    let window = request.from as usize + page_size as usize;
    let mut page = collect::PageCollector::new(
        set,
        &sort,
        request.search_after.as_deref(),
        window,
    );
    // Aggregations still need every match. Ordinary hit pages keep only the
    // result window (`031` INV-005).
    let mut agg_matches = Vec::new();
    let terminated_early = context.for_each_match(&query, request.terminate_after, |matched| {
        page.observe(set, mapping, &matched)?;
        if !request.aggs.is_empty() {
            agg_matches.push(matched);
        }
        Ok(())
    })?;
    let timed_out = request
        .timeout
        .is_some_and(|timeout| started.elapsed() >= timeout);

    let (ordered, total, max_score) = page.finish();
    let hits = collect::page(
        set,
        index,
        &context,
        &query,
        &ordered,
        request.from,
        page_size,
        &request.source,
        request.explain,
    )?;
    let (total_value, total_relation) =
        request
            .track_total_hits
            .report(total, request.from, page_size);

    let aggregations = if request.aggs.is_empty() {
        None
    } else {
        let planned = crate::aggs::validate::plan_buckets(&request.aggs);
        crate::aggs::validate::check_plan(planned, max_buckets)?;
        let request_bytes = crate::aggs::validate::estimate_bytes(&request.aggs, agg_matches.len());
        let field_data_bytes = planned.saturating_mul(256);
        let _budget = breakers.reserve_search(
            request.body_bytes,
            request_bytes,
            field_data_bytes,
        )?;
        Some(crate::aggs::aggregate(
            set,
            mapping,
            registry,
            &agg_matches,
            &request.aggs,
            max_buckets,
        )?)
    };

    Ok(SearchResponse {
        took_ms: started.elapsed().as_millis() as u64,
        timed_out,
        terminated_early,
        shards: ShardsInfo {
            total: set.len().max(1) as u32,
            successful: set.len().max(1) as u32,
            skipped: 0,
            failed: 0,
            failures: Vec::new(),
        },
        total: TotalHits {
            value: total_value,
            relation: total_relation,
        },
        max_score,
        hits,
        aggregations,
        scroll_id: None,
        pit_id: None,
    })
}

/// The request's sort with the `_doc` tie-breaker `search_after` needs.
///
/// Two documents with equal sort values must not be skipped or repeated, so a
/// unique tail is always present. `_doc` is part of the return key, so a client
/// can page with the `sort` array of the last hit without adding a unique field
/// of its own.
fn sort_with_tie_breaker(request: &SearchRequest) -> Vec<SortSpec> {
    let mut sort = request.sort.clone();
    let unique_tail = match sort.last().map(|spec| &spec.kind) {
        Some(SortKind::Doc) => true,
        Some(SortKind::Field(field)) => field == crate::query::SEQ_NO_FIELD,
        _ => false,
    };
    if !sort.is_empty() && !unique_tail {
        sort.push(SortSpec::doc());
    }
    sort
}

/// One scroll create: the first page and the ordered list later pages read.
pub struct ScrollMaterialization {
    /// Every hit of the pinned generation, in scroll order.
    pub hits: Vec<SearchHit>,
    pub page_size: usize,
    pub total: usize,
    pub max_score: Option<f32>,
    pub shards: ShardsInfo,
    pub aggregations: Option<Value>,
    pub took_ms: u64,
    pub timed_out: bool,
}

/// Run a scroll create: execute the query once over the pinned generation and
/// keep the ordered result (`FR-OS-604`).
#[allow(clippy::too_many_arguments)]
pub fn scroll_create(
    set: &SegmentSet,
    index: &str,
    mapping: &IndexMapping,
    registry: &AnalyzerRegistry,
    settings_body: &Value,
    request: &SearchRequest,
    breakers: &crate::breaker::BreakerSet,
    max_buckets: usize,
) -> Result<ScrollMaterialization, SearchError> {
    let started = Instant::now();
    if !request.knn.is_empty() {
        return Err(SearchError::IllegalArgument {
            reason: "a knn request cannot be served by a scroll context; use search_after or a \
                     point-in-time"
                .into(),
        });
    }
    if request.size == 0 {
        return Err(SearchError::IllegalArgument {
            reason: "a scroll needs a positive [size]".into(),
        });
    }
    let bm25 = Bm25Params::from_settings(settings_body)?;
    let query = request.query.lower_strings(mapping)?;
    let context = ExecContext::with_bm25(set, mapping, registry, bm25);
    let (matched, _terminated_early) =
        context.execute_limited(&query, request.terminate_after)?;
    let timed_out = request
        .timeout
        .is_some_and(|timeout| started.elapsed() >= timeout);

    let sort = sort_with_tie_breaker(request);
    let (ordered, total, max_score) = collect::order(set, mapping, &matched, &sort, None)?;
    let all = u32::try_from(ordered.len()).unwrap_or(u32::MAX);
    let hits = collect::page(
        set,
        index,
        &context,
        &query,
        &ordered,
        0,
        all,
        &request.source,
        request.explain,
    )?;
    let aggregations = if request.aggs.is_empty() {
        None
    } else {
        let planned = crate::aggs::validate::plan_buckets(&request.aggs);
        crate::aggs::validate::check_plan(planned, max_buckets)?;
        let request_bytes = crate::aggs::validate::estimate_bytes(&request.aggs, matched.len());
        let field_data_bytes = planned.saturating_mul(256);
        let _budget = breakers.reserve_search(
            request.body_bytes,
            request_bytes,
            field_data_bytes,
        )?;
        Some(crate::aggs::aggregate(
            set,
            mapping,
            registry,
            &matched,
            &request.aggs,
            max_buckets,
        )?)
    };
    Ok(ScrollMaterialization {
        hits,
        page_size: request.size as usize,
        total,
        max_score,
        shards: ShardsInfo {
            total: set.len().max(1) as u32,
            successful: set.len().max(1) as u32,
            skipped: 0,
            failed: 0,
            failures: Vec::new(),
        },
        aggregations,
        took_ms: started.elapsed().as_millis() as u64,
        timed_out,
    })
}

/// `_count`: the same query path, without materializing hits.
pub fn count(
    set: &SegmentSet,
    mapping: &IndexMapping,
    registry: &AnalyzerRegistry,
    request: &SearchRequest,
) -> Result<u64, SearchError> {
    if !request.knn.is_empty() {
        return Err(SearchError::IllegalArgument {
            reason: "_count does not accept a [knn] clause; use _search".into(),
        });
    }
    let context = ExecContext::new(set, mapping, registry);
    let query = request.query.lower_strings(mapping)?;
    Ok(context.execute(&query)?.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_envelope_carries_the_documented_blocks() {
        let response = SearchResponse {
            took_ms: 3,
            timed_out: false,
            terminated_early: false,
            shards: ShardsInfo {
                total: 1,
                successful: 1,
                ..ShardsInfo::default()
            },
            total: TotalHits {
                value: 0,
                relation: "eq",
            },
            max_score: None,
            hits: Vec::new(),
            aggregations: None,
            scroll_id: None,
            pit_id: None,
        };
        let json = response.to_json();
        assert_eq!(json["took"], 3);
        assert_eq!(json["timed_out"], false);
        assert_eq!(json["_shards"]["total"], 1);
        assert_eq!(json["hits"]["total"]["value"], 0);
        assert!(json.get("aggregations").is_none());
    }
}
