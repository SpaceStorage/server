//! Cross-cluster search and replication over the `012` internode seam
//! (`T200`; `FR-OS-1505`, `FR-OS-1506`, `FR-OS-1907`).
//!
//! Remotes are durable `cluster.remote.<name>.seeds` settings. A `tcp://` (or a
//! bare `host:port`) seed is a SpaceStorage peer and is searched over internode
//! frames ([`peer`]). An `http://`/`https://` seed is a foreign OpenSearch
//! endpoint: it is refused by name with `[foreign_federation]` before any
//! query runs, so a cross-cluster response is never partial.
//!
//! The expression is the documented `cluster:index` list. Local parts go through
//! the same [`IndexEngine::search_pipelined`] as `_search`; remote parts go
//! through the peer. The merged envelope adds `_clusters` metadata.

pub mod boundary;
pub mod peer;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde_json::{json, Map, Value};

use crate::error::SearchError;
use crate::index::IndexEngine;
use crate::query::SearchRequest;

/// One configured cluster remote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterRemote {
    pub name: String,
    pub seeds: Vec<String>,
    /// True for an `http(s)://` endpoint, which this build does not federate.
    pub foreign: bool,
}

impl ClusterRemote {
    pub fn mode(&self) -> &'static str {
        if self.foreign {
            "foreign"
        } else {
            "space_storage"
        }
    }
}

/// Read every `cluster.remote.<name>.seeds` row (transient wins).
pub fn remotes_from_settings(settings: &crate::cluster::state::ClusterSettings) -> Vec<ClusterRemote> {
    let mut rows: BTreeMap<String, Value> = BTreeMap::new();
    for map in [&settings.persistent, &settings.transient] {
        for (key, value) in map {
            if let Some(name) = key
                .strip_prefix("cluster.remote.")
                .and_then(|rest| rest.strip_suffix(".seeds"))
            {
                rows.insert(name.to_string(), value.clone());
            }
        }
    }
    rows.into_iter()
        .filter_map(|(name, value)| {
            let seeds: Vec<String> = value
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
            if seeds.is_empty() {
                return None;
            }
            let foreign = seeds
                .iter()
                .any(|seed| seed.starts_with("http://") || seed.starts_with("https://"));
            Some(ClusterRemote {
                name,
                seeds,
                foreign,
            })
        })
        .collect()
}

/// Validate one `cluster.remote.<name>.seeds` value.
pub fn validate_remote_seeds(key: &str, value: &Value) -> Result<(), SearchError> {
    let Some(seeds) = value.as_array() else {
        return Err(SearchError::IllegalArgument {
            reason: format!("setting [{key}] must be an array of seed strings"),
        });
    };
    if seeds.is_empty() {
        return Err(SearchError::IllegalArgument {
            reason: format!("setting [{key}] must name at least one seed"),
        });
    }
    for seed in seeds {
        match seed.as_str() {
            Some(text) if !text.trim().is_empty() => {}
            _ => {
                return Err(SearchError::IllegalArgument {
                    reason: format!("setting [{key}] seeds must be non-empty strings"),
                })
            }
        }
    }
    Ok(())
}

/// Resolve a configured remote that must be a SpaceStorage peer.
pub fn ensure_space_storage_remote(
    engine: &IndexEngine,
    name: &str,
) -> Result<ClusterRemote, SearchError> {
    let remote = engine
        .remote(name)
        .ok_or_else(|| SearchError::ResourceNotFound {
            kind: "cluster remote".into(),
            name: name.to_string(),
        })?;
    if remote.foreign {
        return Err(SearchError::UnsupportedOperation {
            clause: "foreign_federation".into(),
            detail: format!(
                "[foreign_federation] remote [{name}] is an OpenSearch HTTP endpoint; this build \
                 federates only SpaceStorage peers over internode frames (FR-OS-1907); see the \
                 capability matrix row OS-D11-009"
            ),
        });
    }
    Ok(remote)
}

impl IndexEngine {
    /// One configured remote, if any.
    pub fn remote(&self, name: &str) -> Option<ClusterRemote> {
        remotes_from_settings(&self.cluster_settings.read())
            .into_iter()
            .find(|remote| remote.name == name)
    }

    /// Every configured remote.
    pub fn remotes(&self) -> Vec<ClusterRemote> {
        remotes_from_settings(&self.cluster_settings.read())
    }

    /// Replace the secret presented to a peer (the cluster join secret).
    pub fn set_federation_secret(&self, secret: Vec<u8>) {
        *self.federation_secret.write() = secret;
    }

    /// `GET /_remote/info`.
    pub fn remote_info(&self) -> Value {
        let mut body = Map::new();
        for remote in self.remotes() {
            let mode = remote.mode();
            body.insert(
                remote.name,
                json!({
                    "seeds": remote.seeds,
                    "mode": mode,
                    "skip_unavailable": false,
                }),
            );
        }
        Value::Object(body)
    }

    /// `GET /_clusters`.
    pub fn clusters(&self) -> Value {
        json!({
            "remotes": self
                .remotes()
                .iter()
                .map(|remote| json!({
                    "name": remote.name,
                    "seeds": remote.seeds,
                    "mode": remote.mode(),
                }))
                .collect::<Vec<_>>(),
        })
    }

    /// True when `target` names a configured remote (`remote:index`).
    pub fn names_remote(&self, target: &str) -> bool {
        match target.split_once(':') {
            Some((name, _)) => self.remote(name).is_some(),
            None => false,
        }
    }

    /// Execute a `cluster:index` search expression.
    pub async fn search_cross_cluster(
        &self,
        expression: &str,
        request: &SearchRequest,
    ) -> Result<Value, SearchError> {
        let window = request.from.saturating_add(request.size).max(1);
        let mut part_request = request.clone();
        part_request.from = 0;
        part_request.size = window;

        let mut parts: Vec<(Option<String>, Value)> = Vec::new();
        let mut remote_names: BTreeSet<String> = BTreeSet::new();
        for part in expression.split(',').map(str::trim).filter(|part| !part.is_empty()) {
            if let Some((name, index)) = part.split_once(':') {
                if self.remote(name).is_some() {
                    let remote = ensure_space_storage_remote(self, name)?;
                    let mut remote_request = part_request.clone();
                    remote_request.search_pipeline = None;
                    let body = search_body(&remote_request);
                    let payload = json!({
                        "op": "search",
                        "index": index,
                        "body": body,
                    });
                    let payload = serde_json::to_vec(&payload).map_err(|error| {
                        SearchError::IllegalArgument {
                            reason: format!("[peer_payload] does not serialize: {error}"),
                        }
                    })?;
                    let secret = self.federation_secret.read().clone();
                    let response = peer::query(&remote.seeds, &secret, &payload).await?;
                    remote_names.insert(name.to_string());
                    parts.push((Some(name.to_string()), response));
                    continue;
                }
            }
            let index = self.resolve_search_target(part)?;
            let response = self.search_pipelined(&index, &part_request).await?;
            parts.push((None, response.to_json()));
        }
        if parts.is_empty() {
            return Err(SearchError::IllegalArgument {
                reason: "[cross_cluster] expression names no index".into(),
            });
        }
        Ok(merge_cross_cluster(parts, request))
    }

    /// Read one transform page from a SpaceStorage peer (`FR-OS-1508`).
    pub async fn remote_transform_page(
        &self,
        remote_name: &str,
        index: &str,
        query: Option<&crate::query::QueryNode>,
        after: Option<u64>,
        size: u32,
    ) -> Result<Value, SearchError> {
        let remote = ensure_space_storage_remote(self, remote_name)?;
        let payload = json!({
            "op": "transform_page",
            "index": index,
            "query": query.map(|query| query.to_json()),
            "after": after,
            "size": size,
        });
        let payload = serde_json::to_vec(&payload).map_err(|error| {
            SearchError::IllegalArgument {
                reason: format!("[peer_payload] does not serialize: {error}"),
            }
        })?;
        let secret = self.federation_secret.read().clone();
        peer::query(&remote.seeds, &secret, &payload).await
    }
}

/// The documented body a peer executes: the query and the page, not the local
/// pipeline (a pipeline id is local to the peer).
fn search_body(request: &SearchRequest) -> Value {
    let mut body = Map::new();
    if request.query_explicit {
        body.insert("query".into(), request.query.to_json());
    }
    body.insert("from".into(), json!(request.from));
    body.insert("size".into(), json!(request.size));
    body.insert("explain".into(), json!(request.explain));
    body.insert(
        "track_total_hits".into(),
        match request.track_total_hits {
            crate::query::TrackTotal::Exact => json!(true),
            crate::query::TrackTotal::Disabled => json!(false),
            crate::query::TrackTotal::Cap(cap) => json!(cap),
        },
    );
    if let Some(terminate_after) = request.terminate_after {
        body.insert("terminate_after".into(), json!(terminate_after));
    }
    let sort: Vec<Value> = request
        .sort
        .iter()
        .filter_map(|spec| match &spec.kind {
            crate::query::SortKind::Score => Some(json!({"_score": order(spec.order)})),
            crate::query::SortKind::Doc => Some(json!({"_doc": order(spec.order)})),
            crate::query::SortKind::Field(field) if !field.starts_with('_') => {
                Some(json!({field: order(spec.order)}))
            }
            _ => None,
        })
        .collect();
    if !sort.is_empty() {
        body.insert("sort".into(), Value::Array(sort));
    }
    Value::Object(body)
}

fn order(order: crate::query::SortOrder) -> &'static str {
    match order {
        crate::query::SortOrder::Asc => "asc",
        crate::query::SortOrder::Desc => "desc",
    }
}

fn merge_cross_cluster(parts: Vec<(Option<String>, Value)>, request: &SearchRequest) -> Value {
    let mut hits: Vec<Value> = Vec::new();
    let mut shards_total = 0u64;
    let mut shards_successful = 0u64;
    let mut shards_failed = 0u64;
    let mut took = 0u64;
    let mut timed_out = false;
    let mut details = Map::new();
    let mut total_reported = 0u64;
    for (remote, response) in &parts {
        took += response.get("took").and_then(Value::as_u64).unwrap_or(0);
        timed_out |= response.get("timed_out").and_then(Value::as_bool).unwrap_or(false);
        if let Some(shards) = response.get("_shards") {
            shards_total += shards.get("total").and_then(Value::as_u64).unwrap_or(0);
            shards_successful += shards
                .get("successful")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            shards_failed += shards.get("failed").and_then(Value::as_u64).unwrap_or(0);
        }
        total_reported += response
            .pointer("/hits/total/value")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if let Some(list) = response.pointer("/hits/hits").and_then(Value::as_array) {
            for hit in list {
                let mut hit = hit.clone();
                if let Some(remote) = remote {
                    let index = hit
                        .get("_index")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    hit.as_object_mut()
                        .expect("hit object")
                        .insert("_index".into(), json!(format!("{remote}:{index}")));
                }
                hits.push(hit);
            }
        }
        if let Some(remote) = remote {
            details.insert(
                remote.clone(),
                json!({
                    "status": "successful",
                    "took": response.get("took").cloned().unwrap_or(Value::Null),
                    "timed_out": response.get("timed_out").cloned().unwrap_or(json!(false)),
                    "_shards": response.get("_shards").cloned().unwrap_or(Value::Null),
                    "failures": [],
                }),
            );
        }
    }
    hits.sort_by(|left, right| {
        let score = |hit: &Value| hit.get("_score").and_then(Value::as_f64).unwrap_or(0.0);
        score(right)
            .partial_cmp(&score(left))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                let id = |hit: &Value| {
                    hit.get("_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string()
                };
                id(left).cmp(&id(right))
            })
    });
    let page_total = hits.len() as u64;
    let from = request.from as usize;
    let end = from.saturating_add(request.size as usize).min(hits.len());
    let page = if from >= hits.len() {
        Vec::new()
    } else {
        hits.drain(from..end).collect::<Vec<_>>()
    };
    let max_score = page
        .iter()
        .filter_map(|hit| hit.get("_score").and_then(Value::as_f64))
        .fold(None, |best: Option<f64>, score| {
            Some(best.map_or(score, |best| best.max(score)))
        });
    let relation = if parts.len() == 1 && total_reported == page_total {
        "eq"
    } else {
        "gte"
    };
    let remote_count = parts.iter().filter(|(remote, _)| remote.is_some()).count();
    json!({
        "took": took,
        "timed_out": timed_out,
        "_shards": {
            "total": shards_total,
            "successful": shards_successful,
            "skipped": 0,
            "failed": shards_failed,
            "failures": [],
        },
        "hits": {
            "total": {"value": page_total, "relation": relation},
            "max_score": max_score,
            "hits": page,
        },
        "_clusters": {
            "total": parts.len(),
            "successful": parts.len(),
            "skipped": 0,
            "details": details,
        },
        "clusters": remote_count,
    })
}

/// Tiny helper for tests and handlers that need an `Arc` remote list.
pub fn remotes_arc(engine: &IndexEngine) -> Vec<Arc<ClusterRemote>> {
    engine.remotes().into_iter().map(Arc::new).collect()
}
