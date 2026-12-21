//! Search pipelines and hybrid normalization (`T195`–`T197`, `T201`;
//! `FR-OS-1501`, `FR-OS-1502`, `FR-OS-810`).
//!
//! A pipeline is one row in the reserved `.os-pipeline` container, keyed
//! `pipeline/{id}` and parsed at write time. The registry loads before any index
//! opens, so `?search_pipeline=` and `_msearch` header pipelines survive a
//! restart.
//!
//! `_search` and `_msearch` call the same [`IndexEngine::search_pipelined`], so
//! they cannot disagree about a pipeline or about the normalization formula. A
//! request that names no pipeline takes the plain path unchanged.

pub mod normalize;
pub mod search;

pub use normalize::{CombinationTechnique, NormalizationPlan, NormalizationTechnique};
pub use search::{SearchPipeline, SearchProcessor, ProcessorStep};

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{json, Value};
use uuid::Uuid;

use crate::error::SearchError;
use crate::index::{map_type_error, IndexEngine};
use crate::query::{SearchHit, SearchRequest, SearchResponse, ShardsInfo, TotalHits};

/// The reserved catalog container holding search pipeline rows.
pub const SEARCH_PIPELINE_CONTAINER: &str = ".os-pipeline";
/// Row key prefix for one pipeline.
pub const SEARCH_PIPELINE_PREFIX: &str = "pipeline/";

/// Refuse a pipeline id the catalog cannot key.
pub fn validate_pipeline_name(name: &str) -> Result<(), SearchError> {
    if name.is_empty() || name.len() > 255 {
        return Err(SearchError::IllegalArgument {
            reason: "a search pipeline id must be 1..=255 bytes".into(),
        });
    }
    if name.starts_with('_') || name.contains('/') || name.contains('\\') {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "search pipeline id [{name}] must not start with [_] or contain [/]"
            ),
        });
    }
    Ok(())
}

impl IndexEngine {
    fn search_pipeline_container_id(&self) -> Result<Uuid, SearchError> {
        if let Ok(container) = self
            .catalog
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .describe(&self.namespace, SEARCH_PIPELINE_CONTAINER)
        {
            return Ok(container.id);
        }
        let mut catalog = self
            .catalog
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        match catalog.create_from_definition(
            &self.namespace,
            SEARCH_PIPELINE_CONTAINER,
            &crate::index::definition(),
        ) {
            Ok(id) => Ok(id),
            Err(spacestorage_types::TypeError::AlreadyExists) => catalog
                .describe(&self.namespace, SEARCH_PIPELINE_CONTAINER)
                .map(|container| container.id)
                .map_err(|error| SearchError::IllegalArgument {
                    reason: format!(
                        "search pipeline container [{SEARCH_PIPELINE_CONTAINER}] is unavailable: \
                         {error}"
                    ),
                }),
            Err(error) => Err(SearchError::IllegalArgument {
                reason: format!(
                    "catalog refused search pipeline container [{SEARCH_PIPELINE_CONTAINER}]: \
                     {error}"
                ),
            }),
        }
    }

    fn put_search_pipeline_row(&self, key: &str, body: &Value) -> Result<(), SearchError> {
        let container = self.search_pipeline_container_id()?;
        let bytes = serde_json::to_vec(body).map_err(|error| SearchError::CorruptSegment {
            section: "search pipeline".into(),
            detail: error.to_string(),
        })?;
        crate::catalog_projection::put_row(
            &mut self
                .catalog
                .write()
                .unwrap_or_else(|poison| poison.into_inner()),
            container,
            key,
            bytes,
        )
        .map_err(map_type_error)
    }

    fn search_pipeline_rows(&self) -> Result<Vec<(String, Value)>, SearchError> {
        let container = match self
            .catalog
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .describe(&self.namespace, SEARCH_PIPELINE_CONTAINER)
        {
            Ok(container) => container.id,
            Err(spacestorage_types::TypeError::NotFound) => return Ok(Vec::new()),
            Err(error) => {
                return Err(SearchError::IllegalArgument {
                    reason: format!("search pipeline container lookup failed: {error}"),
                })
            }
        };
        let rows: Vec<(String, Vec<u8>)> = {
            let catalog = self
                .catalog
                .read()
                .unwrap_or_else(|poison| poison.into_inner());
            let mut rows = Vec::new();
            for key in catalog.keys(container).map_err(map_type_error)? {
                if let Some(name) = key.strip_prefix(SEARCH_PIPELINE_PREFIX) {
                    if let Some(bytes) = catalog.get(container, &key).map_err(map_type_error)? {
                        rows.push((name.to_string(), bytes.to_vec()));
                    }
                }
            }
            rows
        };
        rows.into_iter()
            .map(|(name, bytes)| {
                serde_json::from_slice(&bytes)
                    .map(|body| (name, body))
                    .map_err(|error| SearchError::CorruptSegment {
                        section: "search pipeline".into(),
                        detail: error.to_string(),
                    })
            })
            .collect()
    }

    fn delete_search_pipeline_row(&self, key: &str) -> Result<bool, SearchError> {
        let container = self.search_pipeline_container_id()?;
        crate::catalog_projection::delete_row(
            &mut self
                .catalog
                .write()
                .unwrap_or_else(|poison| poison.into_inner()),
            container,
            key,
        )
        .map_err(map_type_error)
    }

    /// Load every search pipeline row before any index is opened.
    pub(crate) fn load_search_pipelines(&self) -> Result<(), SearchError> {
        let mut registry = BTreeMap::new();
        for (name, body) in self.search_pipeline_rows()? {
            registry.insert(name.clone(), Arc::new(SearchPipeline::from_json(&name, &body)?));
        }
        *self.search_pipelines.write() = registry;
        Ok(())
    }

    /// `PUT /_search/pipeline/{id}`.
    pub fn put_search_pipeline(&self, name: &str, body: &Value) -> Result<Value, SearchError> {
        let definition = SearchPipeline::from_json(name, body)?;
        self.put_search_pipeline_row(
            &format!("{SEARCH_PIPELINE_PREFIX}{name}"),
            &definition.raw,
        )?;
        self.search_pipelines
            .write()
            .insert(name.to_string(), Arc::new(definition));
        Ok(json!({"acknowledged": true}))
    }

    /// `GET /_search/pipeline/{id}` — `None` when it does not exist.
    pub fn get_search_pipeline(&self, name: &str) -> Option<Arc<SearchPipeline>> {
        self.search_pipelines.read().get(name).cloned()
    }

    /// `GET /_search/pipeline` — every stored pipeline, sorted by id.
    pub fn list_search_pipelines(&self) -> Vec<Arc<SearchPipeline>> {
        self.search_pipelines.read().values().cloned().collect()
    }

    /// `DELETE /_search/pipeline/{id}` — `false` when it did not exist.
    pub fn delete_search_pipeline(&self, name: &str) -> Result<bool, SearchError> {
        validate_pipeline_name(name)?;
        if !self.search_pipelines.read().contains_key(name) {
            return Ok(false);
        }
        self.delete_search_pipeline_row(&format!("{SEARCH_PIPELINE_PREFIX}{name}"))?;
        self.search_pipelines.write().remove(name);
        Ok(true)
    }

    /// One search through an optional named pipeline.
    ///
    /// The same call answers `_search` and every `_msearch` sub-request.
    pub async fn search_pipelined(
        &self,
        index: &str,
        request: &SearchRequest,
    ) -> Result<SearchResponse, SearchError> {
        let Some(id) = request.search_pipeline.as_deref() else {
            return self.search_with_knn(index, request).await;
        };
        if id.is_empty() || id == "_none" {
            return self.search_with_knn(index, request).await;
        }
        let pipeline = self.get_search_pipeline(id).ok_or_else(|| {
            SearchError::ResourceNotFound {
                kind: "search pipeline".into(),
                name: id.to_string(),
            }
        })?;
        let (prepared, original_size) = pipeline.prepare(request)?;
        let mut response = match pipeline.normalization() {
            Some(plan) if !prepared.knn.is_empty() => {
                self.search_hybrid(index, &prepared, plan).await?
            }
            _ => self.search_with_knn(index, &prepared).await?,
        };
        pipeline.apply_response(&mut response, original_size)?;
        Ok(response)
    }

    /// Run the lexical and k-NN phases separately, normalize each phase and
    /// combine the rankings ([`normalize`]).
    async fn search_hybrid(
        &self,
        index: &str,
        request: &SearchRequest,
        plan: &NormalizationPlan,
    ) -> Result<SearchResponse, SearchError> {
        let window = request.from.saturating_add(request.size).max(1) as usize;

        let mut knn = request.clone();
        knn.from = 0;
        knn.size = window as u32;
        knn.query = crate::query::QueryNode::match_all();
        knn.query_explicit = false;
        let knn_response = self.search_with_knn(index, &knn).await?;

        let lexical = if request.query_explicit {
            let mut lexical = request.clone();
            lexical.knn.clear();
            lexical.from = 0;
            lexical.size = window as u32;
            Some(self.search_with_knn(index, &lexical).await?)
        } else {
            None
        };

        let phases: Vec<&SearchResponse> = match &lexical {
            Some(lexical) => vec![lexical, &knn_response],
            None => vec![&knn_response],
        };
        Ok(merge_hybrid(&phases, request, plan))
    }
}

/// Merge already-executed phases into one response.
///
/// Every document is scored once per phase it appears in (`0.0` when absent),
/// each phase is normalized over its own scores, and the per-document values are
/// combined with the plan's weights.
fn merge_hybrid(
    phases: &[&SearchResponse],
    request: &SearchRequest,
    plan: &NormalizationPlan,
) -> SearchResponse {
    // Union of document ids, in first-seen order.
    let mut ids: Vec<String> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for phase in phases {
        for hit in &phase.hits {
            if seen.insert(hit.id.clone()) {
                ids.push(hit.id.clone());
            }
        }
    }

    // Raw score per phase, aligned with `ids`. A document a phase did not
    // score stays `0.0` *after* normalization: only the values the phase
    // actually produced take part in the min/max or L2 reduction.
    let mut phase_scores: Vec<Vec<f64>> = Vec::with_capacity(phases.len());
    for phase in phases {
        let mut by_id: BTreeMap<&str, f64> = BTreeMap::new();
        for hit in &phase.hits {
            by_id.insert(hit.id.as_str(), f64::from(hit.score.unwrap_or(0.0)));
        }
        let mut present: Vec<f64> = Vec::new();
        let mut positions: Vec<usize> = Vec::new();
        let mut scores = vec![0.0f64; ids.len()];
        for (position, id) in ids.iter().enumerate() {
            if let Some(score) = by_id.get(id.as_str()) {
                present.push(*score);
                positions.push(position);
            }
        }
        normalize::normalize(&mut present, plan.normalization);
        for (score, position) in present.into_iter().zip(positions) {
            scores[position] = score;
        }
        phase_scores.push(scores);
    }

    let mut hits: Vec<SearchHit> = Vec::with_capacity(ids.len());
    for (position, id) in ids.iter().enumerate() {
        let values: Vec<f64> = phase_scores
            .iter()
            .map(|scores| scores[position])
            .collect();
        let combined = normalize::combine(&values, &plan.weights, plan.combination);
        // Prefer the lexical hit (it carries any request sort/source filter);
        // fall back to the k-NN hit.
        let mut hit = phases
            .iter()
            .find_map(|phase| phase.hits.iter().find(|hit| &hit.id == id))
            .cloned()
            .expect("union id came from a phase");
        hit.score = Some(combined as f32);
        hits.push(hit);
    }
    // Sort by combined score descending, with `_id` as the deterministic
    // tie-break (the document id is the only stable total order here).
    let mut by_score: Vec<(f32, String, SearchHit)> = hits
        .into_iter()
        .map(|hit| (hit.score.unwrap_or(0.0), hit.id.clone(), hit))
        .collect();
    by_score.sort_by(|left, right| {
        right
            .0
            .partial_cmp(&left.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| left.1.cmp(&right.1))
    });
    let mut hits: Vec<SearchHit> = by_score.into_iter().map(|(_, _, hit)| hit).collect();

    let total = hits.len() as u64;
    let from = request.from as usize;
    let end = from.saturating_add(request.size as usize).min(hits.len());
    hits = if from >= hits.len() {
        Vec::new()
    } else {
        hits.drain(from..end).collect()
    };
    let max_score = hits
        .iter()
        .filter_map(|hit| hit.score)
        .fold(None, |best: Option<f32>, score| {
            Some(best.map_or(score, |best| best.max(score)))
        });
    let shards = phases
        .first()
        .map(|phase| phase.shards.clone())
        .unwrap_or_else(ShardsInfo::default);
    let relation = if phases
        .iter()
        .any(|phase| phase.total.relation == "gte")
    {
        "gte"
    } else {
        "eq"
    };
    let took_ms = phases.iter().map(|phase| phase.took_ms).sum();
    SearchResponse {
        took_ms,
        timed_out: phases.iter().any(|phase| phase.timed_out),
        terminated_early: phases.iter().any(|phase| phase.terminated_early),
        shards,
        total: TotalHits {
            value: total,
            relation,
        },
        max_score,
        hits,
        aggregations: phases.first().and_then(|phase| phase.aggregations.clone()),
        scroll_id: None,
        pit_id: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::SearchHit;

    fn hit(id: &str, score: f32) -> SearchHit {
        SearchHit {
            index: "idx".into(),
            id: id.into(),
            score: Some(score),
            source: Some(json!({"id": id})),
            version: 1,
            seq_no: 1,
            primary_term: 1,
            sort: Vec::new(),
            explanation: None,
        }
    }

    fn response(hits: Vec<SearchHit>) -> SearchResponse {
        SearchResponse {
            took_ms: 1,
            timed_out: false,
            terminated_early: false,
            shards: ShardsInfo::default(),
            total: TotalHits {
                value: hits.len() as u64,
                relation: "eq",
            },
            max_score: None,
            hits,
            aggregations: None,
            scroll_id: None,
            pit_id: None,
        }
    }

    #[test]
    fn hybrid_normalization_ranks_by_combined_score() {
        let lexical = response(vec![hit("a", 10.0), hit("b", 5.0)]);
        let knn = response(vec![hit("b", 0.9), hit("c", 0.5)]);
        let request = SearchRequest {
            size: 10,
            ..SearchRequest::default()
        };
        let plan = NormalizationPlan::default();
        let merged = merge_hybrid(&[&lexical, &knn], &request, &plan);
        let ids: Vec<&str> = merged.hits.iter().map(|hit| hit.id.as_str()).collect();
        // min-max each phase → lexical a=1,b=0 and knn b=1,c=0.
        // arithmetic mean → a=0.5, b=0.5, c=0; tie on b/a resolves on `_id`.
        assert_eq!(ids, vec!["a", "b", "c"]);
        assert_eq!(merged.total.value, 3);
        approx(merged.hits[0].score.unwrap(), 0.5);
    }

    #[test]
    fn hybrid_page_slices_from_and_size() {
        let lexical = response(vec![hit("a", 3.0), hit("b", 2.0), hit("c", 1.0)]);
        let request = SearchRequest {
            from: 1,
            size: 1,
            ..SearchRequest::default()
        };
        let merged = merge_hybrid(&[&lexical], &request, &NormalizationPlan::default());
        assert_eq!(merged.total.value, 3);
        assert_eq!(merged.hits.len(), 1);
        assert_eq!(merged.hits[0].id, "b");
    }

    fn approx(left: f32, right: f32) {
        assert!((left - right).abs() < 1e-6, "expected {right}, got {left}");
    }
}
