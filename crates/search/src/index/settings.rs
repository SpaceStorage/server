//! Index settings read/update (`T101`, `T102`; FR-OS-204/206/207).
//!
//! Settings are persisted inside the index's catalog row (`settings_body`) and
//! never in a search index. Static settings cannot change while the index is
//! open; a dynamic setting is applied to the in-memory metadata and the row in
//! one write. An unknown setting is refused by name instead of being stored and
//! silently ignored.
//!
//! The static/dynamic split mirrors the documented OpenSearch behaviour this
//! build can actually enforce: `number_of_shards`, `uuid`, `creation_date`,
//! `provided_name`, `analysis` and `similarity` are creation-time facts, while
//! `number_of_replicas`, `refresh_interval`, `max_result_window` and the
//! `blocks.*` family are dynamic.

use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::error::SearchError;

use super::metadata::save_row;
use super::{IndexEngine, IndexMetadata, IndexSettings, IndexState};

/// Whether a setting may change on an open index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsScope {
    Static,
    Dynamic,
}

/// Classify a setting, after the optional `index.` prefix has been removed.
pub fn scope_of(setting: &str) -> Option<SettingsScope> {
    let key = setting.strip_prefix("index.").unwrap_or(setting);
    match key {
        "number_of_shards"
        | "uuid"
        | "creation_date"
        | "provided_name"
        | "analysis"
        | "similarity" => Some(SettingsScope::Static),
        "number_of_replicas"
        | "refresh_interval"
        | "max_result_window"
        | "blocks.read_only"
        | "blocks.read_only_allow_delete"
        | "blocks.read"
        | "blocks.write"
        | "blocks.metadata"
        | "lifecycle.name" => Some(SettingsScope::Dynamic),
        other if crate::index::slowlog::is_slowlog_setting(other) => Some(SettingsScope::Dynamic),
        _ => None,
    }
}

/// Flatten a settings body into `(setting, value)` pairs.
///
/// Accepts `{"index":{…}}`, a bare `{"number_of_replicas":2}`, and dotted keys.
/// `analysis` and `similarity` stay whole objects: their inner keys are not
/// index settings and must not be refused one by one.
pub fn flatten(body: &Value) -> Result<Vec<(String, Value)>, SearchError> {
    let object = body.as_object().ok_or_else(|| SearchError::IllegalArgument {
        reason: "settings must be an object".into(),
    })?;
    let mut out = Vec::new();
    for (key, value) in object {
        if key == "index" {
            let inner = value.as_object().ok_or_else(|| SearchError::IllegalArgument {
                reason: "[index] settings must be an object".into(),
            })?;
            for (inner_key, inner_value) in inner {
                flatten_one(inner_key, inner_value, &mut out)?;
            }
        } else {
            flatten_one(key, value, &mut out)?;
        }
    }
    Ok(out)
}

fn flatten_one(
    key: &str,
    value: &Value,
    out: &mut Vec<(String, Value)>,
) -> Result<(), SearchError> {
    let key = key.strip_prefix("index.").unwrap_or(key);
    if key == "blocks" {
        let object = value.as_object().ok_or_else(|| SearchError::IllegalArgument {
            reason: "[blocks] must be an object".into(),
        })?;
        for (name, value) in object {
            out.push((format!("blocks.{name}"), value.clone()));
        }
        return Ok(());
    }
    if key == "lifecycle" {
        let object = value.as_object().ok_or_else(|| SearchError::IllegalArgument {
            reason: "[lifecycle] must be an object".into(),
        })?;
        for (name, value) in object {
            out.push((format!("lifecycle.{name}"), value.clone()));
        }
        return Ok(());
    }
    if key == "search" || key == "indexing" {
        let object = value.as_object().ok_or_else(|| SearchError::IllegalArgument {
            reason: format!("[{key}] must be an object"),
        })?;
        for (name, inner) in object {
            if name == "slowlog" {
                flatten_dotted(&format!("{key}.slowlog"), inner, out);
            } else {
                out.push((format!("{key}.{name}"), inner.clone()));
            }
        }
        return Ok(());
    }
    out.push((key.to_string(), value.clone()));
    Ok(())
}

/// Flatten a nested object into dotted `(prefix.key, leaf)` pairs.
pub(crate) fn flatten_dotted(prefix: &str, value: &Value, out: &mut Vec<(String, Value)>) {
    match value {
        Value::Object(map) => {
            for (name, inner) in map {
                flatten_dotted(&format!("{prefix}.{name}"), inner, out);
            }
        }
        other => out.push((prefix.to_string(), other.clone())),
    }
}

/// The default block a client can read with `include_defaults=true`.
fn defaults(settings: &IndexSettings) -> Value {
    let refresh = match settings.refresh_interval {
        Some(interval) => format!("{}ms", interval.as_millis()),
        None => "-1".to_string(),
    };
    json!({
        "index": {
            "number_of_replicas": settings.number_of_replicas,
            "refresh_interval": refresh,
            "max_result_window": settings.max_result_window,
            "blocks.read_only": false,
            "blocks.read_only_allow_delete": false,
            "blocks.read": false,
            "blocks.write": false,
            "blocks.metadata": false,
        }
    })
}

fn duration_value(setting: &str, value: &Value) -> Result<Option<Duration>, SearchError> {
    match value {
        Value::String(text) if text == "-1" => Ok(None),
        Value::String(text) => super::parse_duration(text).map(Some),
        Value::Number(number) => number
            .as_u64()
            .map(|millis| Some(Duration::from_millis(millis)))
            .ok_or_else(|| SearchError::IllegalArgument {
                reason: format!("[{setting}] must be a non-negative duration"),
            }),
        other => Err(SearchError::IllegalArgument {
            reason: format!("[{setting}] must be a duration string, got {other}"),
        }),
    }
}

fn non_negative_u32(setting: &str, value: &Value) -> Result<u32, SearchError> {
    value
        .as_u64()
        .and_then(|number| u32::try_from(number).ok())
        .ok_or_else(|| SearchError::IllegalArgument {
            reason: format!("[{setting}] must be a non-negative integer"),
        })
}

fn positive_usize(setting: &str, value: &Value) -> Result<usize, SearchError> {
    value
        .as_u64()
        .and_then(|number| usize::try_from(number).ok())
        .filter(|number| *number > 0)
        .ok_or_else(|| SearchError::IllegalArgument {
            reason: format!("[{setting}] must be a positive integer"),
        })
}

fn boolean(setting: &str, value: &Value) -> Result<bool, SearchError> {
    match value {
        Value::Bool(value) => Ok(*value),
        Value::String(text) if text == "true" || text == "" => Ok(true),
        Value::String(text) if text == "false" => Ok(false),
        other => Err(SearchError::IllegalArgument {
            reason: format!("[{setting}] must be a boolean, got {other}"),
        }),
    }
}

/// Write one setting into the persisted body, preserving the flat `index`
/// object shape the create path stores.
fn set_in_body(body: &mut Value, setting: &str, value: Value) {
    if !body.is_object() {
        *body = json!({ "index": {} });
    }
    let index = body
        .as_object_mut()
        .expect("object")
        .entry("index")
        .or_insert_with(|| Value::Object(Map::new()));
    if !index.is_object() {
        *index = Value::Object(Map::new());
    }
    insert_path(
        index.as_object_mut().expect("index object"),
        setting.split('.').collect::<Vec<_>>().as_slice(),
        value,
    );
}

/// Insert one dotted setting, producing the nested body a client reads back
/// (`blocks.write` becomes `{"blocks": {"write": …}}`).
pub(crate) fn insert_path(map: &mut Map<String, Value>, parts: &[&str], value: Value) {
    let Some((head, rest)) = parts.split_first() else {
        return;
    };
    if rest.is_empty() {
        map.insert((*head).to_string(), value);
        return;
    }
    let entry = map
        .entry((*head).to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !entry.is_object() {
        *entry = Value::Object(Map::new());
    }
    insert_path(entry.as_object_mut().expect("object"), rest, value);
}

impl IndexEngine {
    /// `GET /{index}/_settings` (or `/ _settings` for every index).
    pub fn settings_json_for(
        &self,
        names: &[String],
        include_defaults: bool,
    ) -> Result<Value, SearchError> {
        let names: Vec<String> = if names.is_empty() {
            self.index_names()
        } else {
            names.to_vec()
        };
        let mut indices = Map::new();
        for name in names {
            let metadata = self.index(&name)?.metadata();
            let mut settings = metadata.settings_body.clone();
            if !settings.is_object() {
                settings = json!({});
            }
            if include_defaults {
                settings
                    .as_object_mut()
                    .expect("object")
                    .insert("defaults".into(), defaults(&metadata.settings));
            }
            indices.insert(name, json!({ "settings": settings }));
        }
        Ok(json!({ "indices": indices }))
    }

    /// `PUT /{index}/_settings` for one index. Returns the new metadata.
    pub async fn update_settings(
        &self,
        name: &str,
        body: &Value,
    ) -> Result<IndexMetadata, SearchError> {
        let handle = self.index(name)?;
        let mut metadata = handle.metadata();
        let entries = flatten(body)?;
        if entries.is_empty() {
            return Ok(metadata);
        }

        let mut changed_dynamic = false;
        let mut changed_static = false;
        let mut analysis_changed = false;
        let mut lifecycle_policy: Option<Option<String>> = None;
        for (setting, value) in &entries {
            let scope = scope_of(setting).ok_or_else(|| SearchError::UnknownSetting {
                setting: setting.clone(),
            })?;
            if *setting == "number_of_shards" {
                let requested = value
                    .as_u64()
                    .and_then(|number| u32::try_from(number).ok())
                    .filter(|number| *number > 0)
                    .ok_or_else(|| SearchError::IllegalArgument {
                        reason: "[number_of_shards] must be a positive integer".into(),
                    })?;
                if requested != metadata.settings.number_of_shards {
                    return Err(if metadata.state == IndexState::Open {
                        SearchError::StaticSettingRefused {
                            setting: setting.clone(),
                            index: name.to_string(),
                        }
                    } else {
                        SearchError::IllegalArgument {
                            reason: format!(
                                "[number_of_shards] cannot be changed after index [{name}] was \
                                 created; reindex into a new index instead"
                            ),
                        }
                    });
                }
            }
            match scope {
                SettingsScope::Static => {
                    if metadata.state == IndexState::Open {
                        return Err(SearchError::StaticSettingRefused {
                            setting: setting.clone(),
                            index: name.to_string(),
                        });
                    }
                    if setting == "analysis" {
                        analysis_changed = true;
                    }
                    changed_static = true;
                }
                SettingsScope::Dynamic => {
                    match setting.as_str() {
                        "number_of_replicas" => {
                            metadata.settings.number_of_replicas =
                                non_negative_u32(setting, value)?;
                        }
                        "refresh_interval" => {
                            metadata.settings.refresh_interval =
                                duration_value(setting, value)?;
                        }
                        "max_result_window" => {
                            metadata.settings.max_result_window =
                                positive_usize(setting, value)?;
                        }
                        other if other.starts_with("blocks.") => {
                            boolean(other, value)?;
                        }
                        other if crate::index::slowlog::is_slowlog_setting(other) => {
                            crate::index::slowlog::parse_threshold(value)?;
                        }
                        "lifecycle.name" => {
                            let name = match value {
                                Value::Null => String::new(),
                                Value::String(text) => text.clone(),
                                other => {
                                    return Err(SearchError::IllegalArgument {
                                        reason: format!(
                                            "[lifecycle.name] must be a policy name string, got {other}"
                                        ),
                                    })
                                }
                            };
                            if !name.is_empty() && self.ilm_policy(&name).is_none() {
                                return Err(SearchError::ResourceNotFound {
                                    kind: "ILM policy".into(),
                                    name,
                                });
                            }
                            lifecycle_policy = Some((!name.is_empty()).then_some(name));
                        }
                        _ => {}
                    }
                    changed_dynamic = true;
                }
            }
            set_in_body(&mut metadata.settings_body, setting, value.clone());
        }

        if analysis_changed {
            let source = metadata.settings_body.clone();
            let base = self.options.index_root.clone();
            let parsed = crate::store::blocking::offload_result("analysis_settings", move || {
                crate::analysis::custom::parse_analysis_settings(&source, &base)
            })
            .await
            .map_err(|error| SearchError::IllegalArgument {
                reason: format!("analysis settings could not be parsed: {error}"),
            })??;
            metadata.analysis = parsed
                .map(|parsed| parsed.registry)
                .unwrap_or_else(crate::analysis::AnalyzerRegistry::with_builtins);
        }

        if !changed_dynamic && !changed_static {
            return Ok(metadata);
        }
        metadata.generation = metadata.generation.saturating_add(1);
        save_row(self, metadata.uuid, &metadata)?;
        *handle.metadata.write() = metadata.clone();
        if let Some(policy) = lifecycle_policy {
            self.attach_ilm_policy(name, policy.as_deref())?;
        }
        Ok(metadata)
    }

    /// The settings body with the effective runtime values synchronized.
    pub(crate) fn sync_settings_body(metadata: &mut IndexMetadata) {
        set_in_body(
            &mut metadata.settings_body,
            "number_of_replicas",
            json!(metadata.settings.number_of_replicas),
        );
        let refresh = match metadata.settings.refresh_interval {
            Some(interval) => json!(format!("{}ms", interval.as_millis())),
            None => json!("-1"),
        };
        set_in_body(&mut metadata.settings_body, "refresh_interval", refresh);
        set_in_body(
            &mut metadata.settings_body,
            "max_result_window",
            json!(metadata.settings.max_result_window),
        );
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

    #[test]
    fn every_known_setting_has_a_scope_and_unknown_is_none() {
        assert_eq!(super::scope_of("number_of_shards"), Some(super::SettingsScope::Static));
        assert_eq!(
            super::scope_of("index.number_of_replicas"),
            Some(super::SettingsScope::Dynamic)
        );
        assert_eq!(super::scope_of("blocks.read_only"), Some(super::SettingsScope::Dynamic));
        assert_eq!(super::scope_of("no.such.setting"), None);
    }

    #[test]
    fn flatten_accepts_nested_and_dotted_forms() {
        let nested = super::flatten(&json!({
            "index": {"number_of_replicas": 2, "blocks": {"read_only": true}}
        }))
        .unwrap();
        assert!(nested.contains(&("number_of_replicas".into(), json!(2))));
        assert!(nested.contains(&("blocks.read_only".into(), json!(true))));
        let dotted = super::flatten(&json!({"index.number_of_replicas": 3})).unwrap();
        assert!(dotted.contains(&("number_of_replicas".into(), json!(3))));
    }

    #[tokio::test]
    async fn dynamic_settings_apply_and_unknown_is_refused_by_name() {
        let dir = TempDir::new().unwrap();
        let engine = engine(&dir).await;
        engine.create_index("orders", &json!({})).await.unwrap();

        let metadata = engine
            .update_settings(
                "orders",
                &json!({"index": {"number_of_replicas": 2, "refresh_interval": "2s"}}),
            )
            .await
            .unwrap();
        assert_eq!(metadata.settings.number_of_replicas, 2);
        assert_eq!(metadata.settings.refresh_interval, Some(std::time::Duration::from_secs(2)));
        assert_eq!(engine.health("orders").unwrap()["status"], "yellow");

        let error = engine
            .update_settings("orders", &json!({"index": {"not_a_setting": 1}}))
            .await
            .expect_err("unknown setting");
        assert_eq!(error.code(), "illegal_argument_exception");
        assert!(error.to_string().contains("not_a_setting"), "{error}");
    }

    #[tokio::test]
    async fn static_setting_change_on_open_index_requires_close() {
        let dir = TempDir::new().unwrap();
        let engine = engine(&dir).await;
        engine.create_index("orders", &json!({})).await.unwrap();

        let error = engine
            .update_settings("orders", &json!({"index": {"number_of_shards": 2}}))
            .await
            .expect_err("static");
        assert_eq!(error.code(), "illegal_argument_exception");
        assert!(error.to_string().contains("close the index first"), "{error}");

        let error = engine
            .update_settings("orders", &json!({"index": {"analysis": {}}}))
            .await
            .expect_err("static analysis");
        assert!(error.to_string().contains("analysis"), "{error}");
    }

    #[tokio::test]
    async fn settings_are_reported_with_defaults_versus_explicit_values() {
        let dir = TempDir::new().unwrap();
        let engine = engine(&dir).await;
        engine
            .create_index("orders", &json!({"settings": {"number_of_replicas": 1}}))
            .await
            .unwrap();
        let explicit = engine.settings_json_for(&["orders".into()], false).unwrap();
        assert_eq!(
            explicit["indices"]["orders"]["settings"]["index"]["number_of_replicas"],
            1
        );
        let with_defaults = engine.settings_json_for(&["orders".into()], true).unwrap();
        assert_eq!(
            with_defaults["indices"]["orders"]["settings"]["defaults"]["index"]
                ["max_result_window"],
            10_000
        );
    }
}
