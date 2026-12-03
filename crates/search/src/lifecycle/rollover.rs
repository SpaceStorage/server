//! `_rollover` conditions and the data-stream/alias rollover action
//! (`T155`; FR-OS-1003, 213).
//!
//! Five real conditions are evaluated against the current write index:
//! `max_age`, `max_docs`, `max_size`, `max_primary_shard_size` and
//! `max_primary_shard_docs`. No condition means roll over immediately, exactly
//! as documented. A data-stream rollover appends a backing index and moves the
//! `is_write_index: true` alias; an alias rollover creates the requested (or the
//! next numbered) index and moves the alias there.

use serde_json::{json, Map, Value};
use std::time::Duration;

use crate::error::SearchError;
use crate::index::resolve::{ExpandOptions, ExpandWildcards};
use crate::index::IndexEngine;

use super::datastream::{backing_index_name, set_alias_write};
use super::DataStreamDef;

/// The parsed rollover conditions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RolloverConditions {
    pub max_age: Option<Duration>,
    pub max_docs: Option<u64>,
    pub max_size: Option<u64>,
    pub max_primary_shard_size: Option<u64>,
    pub max_primary_shard_docs: Option<u64>,
}

impl RolloverConditions {
    /// Parse `{"conditions": {…}}` or a bare condition object.
    pub fn parse(body: &Value) -> Result<Self, SearchError> {
        let object = match body {
            Value::Null => return Ok(Self::default()),
            Value::Object(map) => map
                .get("conditions")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_else(|| map.clone()),
            other => {
                return Err(SearchError::IllegalArgument {
                    reason: format!("rollover body must be an object, got {other}"),
                })
            }
        };
        let mut conditions = Self::default();
        for (key, value) in object {
            match key.as_str() {
                "max_age" => {
                    let text = value.as_str().ok_or_else(|| SearchError::IllegalArgument {
                        reason: "[max_age] must be a duration string".into(),
                    })?;
                    conditions.max_age = Some(crate::index::parse_duration(text)?);
                }
                "max_docs" => conditions.max_docs = Some(non_negative(&key, &value)?),
                "max_size" => conditions.max_size = Some(bytes(&key, &value)?),
                "max_primary_shard_size" => {
                    conditions.max_primary_shard_size = Some(bytes(&key, &value)?)
                }
                "max_primary_shard_docs" => {
                    conditions.max_primary_shard_docs = Some(non_negative(&key, &value)?)
                }
                other => {
                    return Err(SearchError::UnsupportedOperation {
                        clause: other.to_string(),
                        detail: format!(
                            "rollover condition [{other}] is not max_age, max_docs, max_size, \
                             max_primary_shard_size or max_primary_shard_docs"
                        ),
                    })
                }
            }
        }
        Ok(conditions)
    }

    pub fn is_empty(&self) -> bool {
        self.max_age.is_none()
            && self.max_docs.is_none()
            && self.max_size.is_none()
            && self.max_primary_shard_size.is_none()
            && self.max_primary_shard_docs.is_none()
    }

    /// True when at least one declared condition is met (or none is declared).
    pub fn met(&self, engine: &IndexEngine, index: &str) -> Result<bool, SearchError> {
        if self.is_empty() {
            return Ok(true);
        }
        // Live document count from the index handle; the pinned segment set
        // only advances on flush, and a rollover must see refreshed writes.
        let live_docs = engine.index(index)?.doc_count();
        let stats = engine.index_stats(index).ok();
        if let Some(max_docs) = self.max_docs {
            if live_docs >= max_docs {
                return Ok(true);
            }
        }
        if let Some(max_docs) = self.max_primary_shard_docs {
            if stats
                .as_ref()
                .is_some_and(|stats| stats.shards.iter().any(|shard| shard.docs >= max_docs))
            {
                return Ok(true);
            }
        }
        if let Some(max_size) = self.max_size {
            if stats.as_ref().is_some_and(|stats| stats.store_bytes >= max_size) {
                return Ok(true);
            }
        }
        if let Some(max_size) = self.max_primary_shard_size {
            if stats.as_ref().is_some_and(|stats| {
                stats
                    .shards
                    .iter()
                    .any(|shard| shard.store_bytes >= max_size)
            }) {
                return Ok(true);
            }
        }
        if let Some(max_age) = self.max_age {
            let metadata = engine.index(index)?.metadata();
            let created = creation_millis(&metadata.settings_body);
            let age = Duration::from_millis(engine.touch_now().saturating_sub(created));
            if age >= max_age {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The condition block the response reports, with the real values observed.
    pub fn report(&self, engine: &IndexEngine, index: &str) -> Value {
        let stats = engine.index_stats(index).ok();
        let live_docs = engine.index(index).ok().map(|handle| handle.doc_count());
        let mut out = Map::new();
        if let Some(max_age) = self.max_age {
            let created = engine
                .index(index)
                .ok()
                .map(|handle| creation_millis(&handle.metadata().settings_body))
                .unwrap_or(0);
            let age = engine.touch_now().saturating_sub(created);
            out.insert(
                "max_age".into(),
                json!({ "threshold": format!("{}ms", max_age.as_millis()), "actual": age }),
            );
        }
        if let Some(max_docs) = self.max_docs {
            out.insert(
                "max_docs".into(),
                json!({ "threshold": max_docs, "actual": live_docs.unwrap_or(0) }),
            );
        }
        if let Some(max_size) = self.max_size {
            out.insert(
                "max_size".into(),
                json!({ "threshold": max_size, "actual": stats.as_ref().map(|s| s.store_bytes).unwrap_or(0) }),
            );
        }
        if let Some(max_size) = self.max_primary_shard_size {
            let actual = stats
                .as_ref()
                .and_then(|s| s.shards.iter().map(|shard| shard.store_bytes).max())
                .unwrap_or(0);
            out.insert(
                "max_primary_shard_size".into(),
                json!({ "threshold": max_size, "actual": actual }),
            );
        }
        if let Some(max_docs) = self.max_primary_shard_docs {
            let actual = stats
                .as_ref()
                .and_then(|s| s.shards.iter().map(|shard| shard.docs).max())
                .unwrap_or(0);
            out.insert(
                "max_primary_shard_docs".into(),
                json!({ "threshold": max_docs, "actual": actual }),
            );
        }
        Value::Object(out)
    }
}

fn non_negative(key: &str, value: &Value) -> Result<u64, SearchError> {
    value
        .as_u64()
        .ok_or_else(|| SearchError::IllegalArgument {
            reason: format!("[{key}] must be a non-negative integer"),
        })
}

fn bytes(key: &str, value: &Value) -> Result<u64, SearchError> {
    if let Some(number) = value.as_u64() {
        return Ok(number);
    }
    let text = value.as_str().ok_or_else(|| SearchError::IllegalArgument {
        reason: format!("[{key}] must be a byte size string"),
    })?;
    let split = text
        .find(|ch: char| !ch.is_ascii_digit() && ch != '.')
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let number: f64 = number.parse().map_err(|_| SearchError::IllegalArgument {
        reason: format!("[{key}] value [{text}] is not a byte size"),
    })?;
    let multiplier = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1.0,
        "kb" => 1024.0,
        "mb" => 1024.0 * 1024.0,
        "gb" => 1024.0 * 1024.0 * 1024.0,
        "tb" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        other => {
            return Err(SearchError::IllegalArgument {
                reason: format!("[{key}] unit [{other}] is not b|kb|mb|gb|tb"),
            })
        }
    };
    Ok((number * multiplier) as u64)
}

fn creation_millis(settings_body: &Value) -> u64 {
    settings_body
        .get("index")
        .and_then(|index| index.get("creation_date"))
        .and_then(|value| {
            value
                .as_u64()
                .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
        })
        .unwrap_or(0)
}

impl IndexEngine {
    /// `POST /{alias-or-data-stream}/_rollover[/{new_index}]`.
    pub async fn rollover(
        &self,
        target: &str,
        body: &Value,
        new_index: Option<&str>,
    ) -> Result<Value, SearchError> {
        if self.data_stream(target).is_some() {
            return self
                .rollover_data_stream(target, body, new_index)
                .await;
        }
        self.rollover_alias(target, body, new_index).await
    }

    /// The `?dry_run=true` report: the real conditions observed on the concrete
    /// write target, with no index created and no alias moved.
    pub fn rollover_dry_run(&self, target: &str, body: &Value) -> Result<Value, SearchError> {
        let conditions = RolloverConditions::parse(body)?;
        // Conditions are observed on the concrete write target, so a data
        // stream reports the counters of its current write index.
        let observed = self.resolve_write_target(target)?;
        Ok(json!({
            "acknowledged": false,
            "shards_acknowledged": false,
            "old_index": target,
            "new_index": target,
            "rolled_over": false,
            "dry_run": true,
            "conditions": conditions.report(self, &observed),
        }))
    }

    async fn rollover_data_stream(
        &self,
        name: &str,
        body: &Value,
        new_index: Option<&str>,
    ) -> Result<Value, SearchError> {
        let mut def = self
            .data_stream(name)
            .ok_or_else(|| SearchError::ResourceNotFound {
                kind: "data stream".into(),
                name: name.to_string(),
            })?;
        let conditions = RolloverConditions::parse(body)?;
        let write = def
            .write_index()
            .map(str::to_string)
            .ok_or_else(|| SearchError::CorruptSegment {
                section: "data stream".into(),
                detail: format!("data stream [{name}] has no backing index"),
            })?;
        let met = conditions.met(self, &write)?;
        if !met {
            return Ok(rollover_response(
                &write,
                &write,
                false,
                conditions.report(self, &write),
            ));
        }
        let generation = def.generation.saturating_add(1);
        let index = match new_index {
            Some(explicit) => explicit.to_string(),
            None => backing_index_name(name, generation),
        };
        let template = self.data_stream_rollover_template(&def)?;
        self.create_backing_index(name, &index, &template, true).await?;
        set_alias_write(self, &write, name, false)?;
        def.indices.push(index.clone());
        def.generation = generation;
        self.save_data_stream(&def)?;
        Ok(rollover_response(
            &write,
            &index,
            true,
            conditions.report(self, &index),
        ))
    }

    async fn rollover_alias(
        &self,
        alias: &str,
        body: &Value,
        new_index: Option<&str>,
    ) -> Result<Value, SearchError> {
        let targets = self.resolve_names(
            alias,
            ExpandOptions {
                expand_wildcards: ExpandWildcards::ALL,
                ignore_unavailable: false,
                allow_no_indices: false,
            },
        )?;
        let mut write: Option<String> = None;
        for index in &targets {
            let metadata = self.index(index)?.metadata();
            if metadata
                .aliases
                .get(alias)
                .and_then(|body| body.get("is_write_index"))
                .and_then(Value::as_bool)
                == Some(true)
            {
                write = Some(index.clone());
                break;
            }
        }
        let write = match write {
            Some(write) => write,
            None if targets.len() == 1 => targets[0].clone(),
            None => {
                return Err(SearchError::IllegalArgument {
                    reason: format!(
                        "alias [{alias}] has no write index; set is_write_index on exactly one \
                         target before rolling over"
                    ),
                })
            }
        };
        let conditions = RolloverConditions::parse(body)?;
        if !conditions.met(self, &write)? {
            return Ok(rollover_response(
                &write,
                &write,
                false,
                conditions.report(self, &write),
            ));
        }
        let index = match new_index {
            Some(explicit) => explicit.to_string(),
            None => format!("{}-{:06}", alias, targets.len() + 1),
        };
        self.create_index(&index, &json!({})).await?;
        set_alias_write(self, &index, alias, true)?;
        set_alias_write(self, &write, alias, false)?;
        Ok(rollover_response(
            &write,
            &index,
            true,
            conditions.report(self, &index),
        ))
    }

    /// The composed template for a new backing index: the stored template if it
    /// still exists, otherwise a fresh match by the data-stream name.
    fn data_stream_rollover_template(&self, def: &DataStreamDef) -> Result<Value, SearchError> {
        if let Some(body) = self.index_template_body(&def.template)? {
            return Ok(body);
        }
        self.data_stream_template_for(&def.name).map(|(_, body)| body)
    }
}

fn rollover_response(old: &str, new: &str, rolled_over: bool, conditions: Value) -> Value {
    json!({
        "acknowledged": rolled_over,
        "shards_acknowledged": rolled_over,
        "old_index": old,
        "new_index": new,
        "rolled_over": rolled_over,
        "dry_run": false,
        "conditions": conditions,
    })
}
