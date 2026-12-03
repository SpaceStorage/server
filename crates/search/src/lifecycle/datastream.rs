//! Data streams with generations and one write index (`T153`/`T154`;
//! FR-OS-1001, 1002; `[US6]`).
//!
//! A data stream is a named, ordered set of hidden backing indices. The newest
//! index is the only write index: it carries the stream name as an alias with
//! `is_write_index: true`, and every older backing index carries the same alias
//! with `is_write_index: false`. Writes to a non-write backing index are refused
//! by name. The definition is a durable `.os-lifecycle` row.

use serde_json::{json, Map, Value};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::SearchError;
use crate::index::metadata::save_row;
use crate::index::{IndexEngine, IndexMetadata};

use super::{DataStreamDef, ILM_MODE_RUNNING, ILM_MODE_STOPPED, ILM_STATUS_ROW};

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// `yyyy.MM.dd` in UTC, computed without a calendar crate.
pub(crate) fn utc_date() -> String {
    let secs = now_millis() / 1000;
    let days = (secs / 86_400) as i64;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}.{month:02}.{day:02}")
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// The conventional backing-index name for a generation.
pub(crate) fn backing_index_name(stream: &str, generation: u32) -> String {
    format!(".ds-{stream}-{}-{generation:06}", utc_date())
}

/// Rewrite one index's alias entry with an explicit `is_write_index` flag.
pub(crate) fn set_alias_write(
    engine: &IndexEngine,
    index: &str,
    alias: &str,
    is_write_index: bool,
) -> Result<(), SearchError> {
    let handle = engine.index(index)?;
    let mut metadata = handle.metadata();
    metadata
        .aliases
        .insert(alias.to_string(), json!({ "is_write_index": is_write_index }));
    metadata.write_index = is_write_index;
    metadata.generation = metadata.generation.saturating_add(1);
    save_row(engine, metadata.uuid, &metadata)?;
    *handle.metadata.write() = metadata;
    Ok(())
}

impl IndexEngine {
    /// `PUT /_data_stream/{name}`.
    pub async fn create_data_stream(&self, name: &str, body: &Value) -> Result<Value, SearchError> {
        if body.as_object().is_none_or(|object| !object.is_empty()) {
            return Err(SearchError::IllegalArgument {
                reason: "a create data stream body must be an empty object".into(),
            });
        }
        if name.is_empty()
            || name.starts_with('.')
            || name.chars().any(|ch| ch.is_ascii_uppercase())
            || name
                .chars()
                .any(|ch| matches!(ch, '\\' | '/' | '*' | '?' | '"' | '<' | '>' | '|' | ' ' | ',' | '#' | ':'))
        {
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "[invalid_index_name_exception] a data stream name must be lowercase with no \
                     wildcard or reserved character, got [{name}]"
                ),
            });
        }
        if self.data_stream(name).is_some() {
            return Err(SearchError::ResourceAlreadyExists {
                kind: "data stream".into(),
                name: name.to_string(),
            });
        }
        if self.indices.read().contains_key(name)
            || self
                .index_names()
                .iter()
                .any(|index| self.index(index).ok().is_some_and(|handle| {
                    handle.metadata().aliases.contains_key(name)
                }))
        {
            return Err(SearchError::ResourceAlreadyExists {
                kind: "data stream".into(),
                name: name.to_string(),
            });
        }
        let (template_name, template) = self.data_stream_template_for(name)?;
        let index = backing_index_name(name, 1);
        self.create_backing_index(name, &index, &template, true).await?;
        let def = DataStreamDef {
            name: name.to_string(),
            generation: 1,
            indices: vec![index],
            template: template_name,
        };
        self.save_data_stream(&def)?;
        Ok(json!({ "acknowledged": true }))
    }

    /// Create one backing index from a data-stream template.
    pub(crate) async fn create_backing_index(
        &self,
        stream: &str,
        index: &str,
        template: &Value,
        write_index: bool,
    ) -> Result<IndexMetadata, SearchError> {
        let mut aliases = match template.get("aliases") {
            Some(Value::Object(map)) => map.clone(),
            _ => Map::new(),
        };
        aliases.insert(
            stream.to_string(),
            json!({ "is_write_index": write_index }),
        );
        let body = json!({
            "settings": template.get("settings").cloned().unwrap_or_else(|| json!({})),
            "mappings": template.get("mappings").cloned().unwrap_or_else(|| json!({})),
            "aliases": aliases,
        });
        self.create_index_from_lifecycle(index, &body, true, Some(stream), write_index)
            .await
    }

    /// `GET /_data_stream` and `GET /_data_stream/{name}`.
    pub fn data_streams_json(&self, name: Option<&str>) -> Result<Value, SearchError> {
        let defs = match name {
            Some(name) => vec![self.data_stream(name).ok_or_else(|| {
                SearchError::ResourceNotFound {
                    kind: "data stream".into(),
                    name: name.to_string(),
                }
            })?],
            None => self.data_streams(),
        };
        let streams: Vec<Value> = defs
            .iter()
            .map(|def| {
                let mut indices = Vec::new();
                for index in &def.indices {
                    let uuid = self
                        .index(index)
                        .map(|handle| handle.metadata().uuid.to_string())
                        .unwrap_or_default();
                    indices.push(json!({ "index_name": index, "index_uuid": uuid }));
                }
                let status = if def
                    .write_index()
                    .and_then(|index| self.health(index).ok())
                    .and_then(|health| health.get("status").and_then(Value::as_str).map(str::to_string))
                    .is_some()
                {
                    "GREEN"
                } else {
                    "RED"
                };
                json!({
                    "name": def.name,
                    "timestamp_field": { "name": "@timestamp" },
                    "indices": indices,
                    "generation": def.generation,
                    "status": status,
                    "template": def.template,
                    "hidden": true,
                })
            })
            .collect();
        Ok(json!({ "data_streams": streams }))
    }

    /// `DELETE /_data_stream/{name}`.
    pub fn delete_data_stream(&self, name: &str) -> Result<Value, SearchError> {
        let def = self
            .data_stream(name)
            .ok_or_else(|| SearchError::ResourceNotFound {
                kind: "data stream".into(),
                name: name.to_string(),
            })?;
        for index in &def.indices {
            // The metadata row is the truth; a backing index already gone is
            // not a reason to leave the stream half-deleted.
            let _ = self.delete_index(index);
        }
        self.delete_lifecycle_row(&format!("{}{}", super::DATA_STREAM_PREFIX, name))?;
        self.lifecycle.write().data_streams.remove(name);
        Ok(json!({ "acknowledged": true }))
    }

    /// The data stream that owns `index`, when it is a backing index.
    pub fn data_stream_of_index(&self, index: &str) -> Option<String> {
        self.index(index)
            .ok()
            .and_then(|handle| handle.metadata().data_stream)
    }

    /// The write index of a data stream, or a named refusal.
    pub fn data_stream_write_index(&self, name: &str) -> Result<String, SearchError> {
        let def = self
            .data_stream(name)
            .ok_or_else(|| SearchError::ResourceNotFound {
                kind: "data stream".into(),
                name: name.to_string(),
            })?;
        def.write_index()
            .map(str::to_string)
            .ok_or_else(|| SearchError::CorruptSegment {
                section: "data stream".into(),
                detail: format!("data stream [{name}] has no backing index"),
            })
    }

    /// `POST /_data_stream/{name}/_rollover`.
    ///
    /// The named-stream route is the data-stream rollover: unlike the generic
    /// `/{alias}/_rollover` it never falls back to alias resolution, so an
    /// unknown name is a named `data stream` 404 rather than an alias error.
    pub async fn data_stream_rollover(
        &self,
        name: &str,
        body: &Value,
        dry_run: bool,
    ) -> Result<Value, SearchError> {
        if self.data_stream(name).is_none() {
            return Err(SearchError::ResourceNotFound {
                kind: "data stream".into(),
                name: name.to_string(),
            });
        }
        if dry_run {
            return self.rollover_dry_run(name, body);
        }
        self.rollover(name, body, None).await
    }

    /// `GET /_data_stream[/{name}]/_stats`.
    ///
    /// Every counter is the same one `_cat/indices` and `_stats` read
    /// (`index_stats`), so the stream totals agree with the per-index rows by
    /// construction: `backing_indices` is the real backing-index count, and
    /// `total_store_size_bytes` is the sum of their primary store sizes.
    pub fn data_stream_stats_json(&self, name: Option<&str>) -> Result<Value, SearchError> {
        let defs = match name {
            Some(name) => vec![self.data_stream(name).ok_or_else(|| {
                SearchError::ResourceNotFound {
                    kind: "data stream".into(),
                    name: name.to_string(),
                }
            })?],
            None => self.data_streams(),
        };
        let mut rows = Vec::with_capacity(defs.len());
        let mut shard_total = 0u64;
        let mut shard_successful = 0u64;
        let mut total_store_size = 0u64;
        let mut total_backing = 0u64;
        for def in &defs {
            let mut store_size = 0u64;
            let mut docs = 0u64;
            let mut backing = 0u64;
            for index in &def.indices {
                let stats = self.index_stats(index)?;
                backing += 1;
                docs = docs.saturating_add(stats.docs);
                store_size = store_size.saturating_add(stats.store_bytes);
                for shard in &stats.shards {
                    shard_total += 1;
                    if shard.state == "active" {
                        shard_successful += 1;
                    }
                }
            }
            let write_index = def.write_index().unwrap_or("").to_string();
            let lifecycle = self
                .managed_index(&write_index)
                .map(|managed| {
                    json!({
                        "managed": true,
                        "policy_id": managed.policy_id,
                        "kind": managed.kind.as_str(),
                        "state": managed.state,
                    })
                })
                .unwrap_or_else(|| json!({ "managed": false }));
            total_store_size = total_store_size.saturating_add(store_size);
            total_backing = total_backing.saturating_add(backing);
            rows.push(json!({
                "data_stream": def.name,
                "backing_indices": backing,
                "store_size_bytes": store_size,
                "docs": docs,
                "generation": def.generation,
                "write_index": write_index,
                "lifecycle": lifecycle,
            }));
        }
        Ok(json!({
            "_shards": {
                "total": shard_total,
                "successful": shard_successful,
                "failed": shard_total.saturating_sub(shard_successful),
            },
            "data_stream_count": rows.len(),
            "backing_indices": total_backing,
            "total_store_size_bytes": total_store_size,
            "data_streams": rows,
        }))
    }

    /// Persist the ILM operation-mode marker once, so `_ilm/status` reads a row
    /// rather than a constant.
    pub(crate) fn ensure_ilm_status(&self) -> Result<(), SearchError> {
        if self.lifecycle.read().operation_mode.is_empty() {
            self.put_lifecycle_row(ILM_STATUS_ROW, &json!({ "operation_mode": "RUNNING" }))?;
            self.lifecycle.write().operation_mode = "RUNNING".into();
        }
        Ok(())
    }

    /// `POST /_ilm/start` and `POST /_ilm/stop`.
    ///
    /// The mode is a durable `.os-lifecycle` row, so `_ilm/status` and the
    /// executor read the same value and a restart resumes it.
    pub fn set_ilm_operation_mode(&self, mode: &str) -> Result<Value, SearchError> {
        if mode != ILM_MODE_RUNNING && mode != ILM_MODE_STOPPED {
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "ILM operation mode must be {ILM_MODE_RUNNING} or {ILM_MODE_STOPPED}, got [{mode}]"
                ),
            });
        }
        self.put_lifecycle_row(ILM_STATUS_ROW, &json!({ "operation_mode": mode }))?;
        self.lifecycle.write().operation_mode = mode.to_string();
        Ok(json!({ "acknowledged": true }))
    }

    pub(crate) fn touch_now(&self) -> u64 {
        now_millis()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, RwLock};

    use serde_json::json;
    use tempfile::TempDir;

    use spacestorage_storage::SyncMode;
    use spacestorage_types::ContainerCatalog;

    use crate::index::IndexEngine;
    use crate::SearchOptions;

    async fn engine(dir: &TempDir) -> IndexEngine {
        IndexEngine::open(
            SearchOptions::rooted_at(dir.path()),
            Arc::new(RwLock::new(ContainerCatalog::complete_product())),
            "testns",
            "node-1",
            SyncMode::Fdatasync,
        )
        .await
        .expect("engine opens")
    }

    async fn template(engine: &IndexEngine) {
        engine
            .put_index_template(
                "logs-template",
                &json!({
                    "index_patterns": ["logs-*"],
                    "data_stream": {},
                    "template": {
                        "settings": { "number_of_replicas": 0 },
                        "mappings": { "properties": { "@timestamp": { "type": "date" } } }
                    }
                }),
            )
            .unwrap();
    }

    #[tokio::test]
    async fn data_stream_create_get_delete() {
        let dir = TempDir::new().unwrap();
        let engine = engine(&dir).await;
        template(&engine).await;

        engine
            .create_data_stream("logs-app", &json!({}))
            .await
            .unwrap();
        let def = engine.data_stream("logs-app").expect("data stream");
        assert_eq!(def.generation, 1);
        assert_eq!(def.indices.len(), 1);
        assert!(def.indices[0].starts_with(".ds-logs-app-"));

        let json = engine.data_streams_json(Some("logs-app")).unwrap();
        let rows = json["data_streams"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["generation"], 1);
        assert_eq!(rows[0]["status"], "GREEN");

        engine.delete_data_stream("logs-app").unwrap();
        assert!(engine.data_stream("logs-app").is_none());
        assert!(engine.index(&def.indices[0]).is_err());
    }

    #[tokio::test]
    async fn data_stream_generation_increments_and_write_index_is_unique() {
        let dir = TempDir::new().unwrap();
        let engine = engine(&dir).await;
        template(&engine).await;
        engine
            .create_data_stream("logs-app", &json!({}))
            .await
            .unwrap();

        engine
            .rollover("logs-app", &json!({}), None)
            .await
            .unwrap();
        let def = engine.data_stream("logs-app").unwrap();
        assert_eq!(def.generation, 2);
        assert_eq!(def.indices.len(), 2);
        assert!(def.indices[1].starts_with(".ds-logs-app-"));

        let writers: Vec<String> = def
            .indices
            .iter()
            .filter(|index| {
                engine
                    .index(index)
                    .unwrap()
                    .metadata()
                    .aliases
                    .get("logs-app")
                    .and_then(|body| body.get("is_write_index"))
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false)
            })
            .cloned()
            .collect();
        assert_eq!(writers, vec![def.indices[1].clone()]);
    }

    #[tokio::test]
    async fn write_to_non_write_backing_index_is_refused() {
        let dir = TempDir::new().unwrap();
        let engine = engine(&dir).await;
        template(&engine).await;
        engine
            .create_data_stream("logs-app", &json!({}))
            .await
            .unwrap();
        engine
            .rollover("logs-app", &json!({}), None)
            .await
            .unwrap();
        let def = engine.data_stream("logs-app").unwrap();
        let old = def.indices[0].clone();

        let error = engine
            .index_document(&old, Some("1"), &json!({ "message": "x" }), &Default::default())
            .await
            .expect_err("an old backing index is not writable");
        assert_eq!(error.code(), "illegal_argument_exception");
        assert!(error.to_string().contains("write index"), "{error}");

        let write = def.write_index().unwrap().to_string();
        engine
            .index_document(&write, Some("1"), &json!({ "message": "x" }), &Default::default())
            .await
            .expect("the write index accepts writes");
    }
}
