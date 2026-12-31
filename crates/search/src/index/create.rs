//! Index create / get / delete and mapping & alias mutation (`T053`).
//!
//! Create validates the name, the settings and the mapping before any catalog
//! write, refuses `number_of_shards > 1` with the exact Increment-1 wording
//! (`contracts/http-surface-increment1.md` §2.1), stores the metadata as a
//! catalog row plus the `meta.json` recovery aid, and opens the single shard.
//! Delete removes the row, the container and the data tree.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use uuid::Uuid;

use spacestorage_types::{L3Model, TypeError};

use crate::analysis::AnalyzerRegistry;
use crate::error::SearchError;
use crate::mapping::{FieldMapper, IndexMapping};

use super::metadata::{remove_index_data, save_row};
use super::{IndexEngine, IndexMetadata, IndexSettings, IndexState};

impl IndexEngine {
    /// `PUT /{index}`. Returns the freshly created metadata.
    pub async fn create_index(
        &self,
        name: &str,
        body: &Value,
    ) -> Result<IndexMetadata, SearchError> {
        // `cluster.max_shards_per_node` is a real dynamic setting: a new index
        // that would cross it is refused naming the setting and the counts
        // (`FR-OS-1315`), never silently created past the limit.
        if let Some(limit) = self.max_shards_per_node() {
            let requested = u64::from(self.options.number_of_shards);
            let existing = self.total_primary_shards() as u64;
            if existing.saturating_add(requested) > limit as u64 {
                return Err(SearchError::IllegalArgument {
                    reason: format!(
                        "creating [{name}] needs {requested} more primary shards but \
                         [cluster.max_shards_per_node] is [{limit}] and [{existing}] are already \
                         allocated"
                    ),
                });
            }
        }
        self.create_index_inner(name, body, true, true, false, None, false)
            .await
    }

    /// Create an index from a snapshot body without composing a live template.
    ///
    /// A restore must reproduce the captured settings/mappings/aliases exactly;
    /// applying whatever template happens to match the new name would silently
    /// change the restored index (`FR-OS-1314`).
    pub(crate) async fn create_index_from_snapshot(
        &self,
        name: &str,
        body: &Value,
    ) -> Result<IndexMetadata, SearchError> {
        self.create_index_inner(name, body, false, false, false, None, false)
            .await
    }

    /// Create a data-stream backing index from an already-composed template.
    ///
    /// The template was resolved by the caller (`T154`), so it is not composed a
    /// second time; the hidden/data-stream/write-index flags are persisted with
    /// the metadata row and survive a restart.
    pub(crate) async fn create_index_from_lifecycle(
        &self,
        name: &str,
        body: &Value,
        hidden: bool,
        data_stream: Option<&str>,
        write_index: bool,
    ) -> Result<IndexMetadata, SearchError> {
        self.create_index_inner(name, body, true, false, hidden, data_stream, write_index)
            .await
    }

    async fn create_index_inner(
        &self,
        name: &str,
        body: &Value,
        creation: bool,
        compose_template: bool,
        hidden: bool,
        data_stream: Option<&str>,
        write_index: bool,
    ) -> Result<IndexMetadata, SearchError> {
        let _create_guard = self.create_lock.lock().await;
        super::validate_index_name(name)?;
        if self.indices.read().contains_key(name) {
            return Err(SearchError::IndexAlreadyExists {
                index: name.to_string(),
            });
        }
        let committed_container = {
            let cat = self
                .catalog
                .read()
                .unwrap_or_else(|poison| poison.into_inner());
            match cat.describe(&self.namespace, name) {
                Ok(described) if described.model == L3Model::SearchIndex => Some(described.id),
                Ok(_) => {
                    return Err(SearchError::IndexAlreadyExists {
                        index: name.to_string(),
                    })
                }
                Err(TypeError::NotFound) => None,
                Err(error) => {
                    return Err(SearchError::IllegalArgument {
                        reason: format!("catalog lookup for index [{name}] failed: {error}"),
                    })
                }
            }
        };

        let object = match body {
            Value::Null => Map::new(),
            Value::Object(map) => map.clone(),
            other => {
                return Err(SearchError::IllegalArgument {
                    reason: format!("create index body must be an object, got {other}"),
                })
            }
        };
        // A matching composable index template composes first; the request body
        // overrides it (`FR-OS-208`). Composition is deterministic and a
        // same-priority conflict is refused before any catalog write. A restore
        // keeps the captured body verbatim.
        let object = if creation && compose_template {
            match self.resolve_template_for_index(name)? {
                Some(template) => self.apply_template_to_create(&template, &object),
                None => object,
            }
        } else {
            object
        };

        let settings_body = match object.get("settings") {
            None | Some(Value::Null) => json!({}),
            Some(value @ Value::Object(_)) => value.clone(),
            Some(other) => {
                return Err(SearchError::IllegalArgument {
                    reason: format!("[settings] must be an object, got {other}"),
                })
            }
        };


        let settings = if creation {
            super::parse_create_settings(
                &settings_body,
                self.options.number_of_shards,
                self.options.refresh_interval,
                self.effective_max_result_window(),
            )?
        } else {
            // A restore is a reload of a captured body, exactly like a catalog
            // row: the shard count it records is opened as written, not refused.
            super::parse_settings(
                &settings_body,
                self.options.number_of_shards,
                self.options.refresh_interval,
                self.options.max_result_window,
            )?
        };

        // Custom analysis is parsed (and a synonym file read) before any
        // catalog write, on the blocking seam: a missing file is a refusal with
        // the path, never a silently empty synonym set.
        let analysis_source = settings_body.clone();
        let analysis_base = self.options.index_root.clone();
        let parsed_analysis = crate::store::blocking::offload_result(
            "analysis_settings",
            move || {
                crate::analysis::custom::parse_analysis_settings(
                    &analysis_source,
                    &analysis_base,
                )
            },
        )
        .await
        .map_err(|error| SearchError::IllegalArgument {
            reason: format!("analysis settings could not be parsed: {error}"),
        })??;
        let (analysis, analysis_settings) = match parsed_analysis {
            Some(parsed) => (parsed.registry, Some(parsed.settings)),
            None => (AnalyzerRegistry::with_builtins(), None),
        };

        let mapping = match object.get("mappings") {
            None | Some(Value::Null) => IndexMapping::empty(),
            Some(value) => IndexMapping::from_json(value)?,
        };
        mapping.validate()?;
        let tsds = crate::timeseries::tsds::prepare_creation(name, &settings_body, &mapping)?;
        refuse_later_fields(&mapping, tsds.is_some())?;

        let aliases = match object.get("aliases") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(map)) => map.clone(),
            Some(other) => {
                return Err(SearchError::IllegalArgument {
                    reason: format!("[aliases] must be an object, got {other}"),
                })
            }
        };

        let container = if let Some(id) = committed_container {
            id
        } else {
            self.catalog
                .write()
                .unwrap_or_else(|poison| poison.into_inner())
                .create_from_definition(&self.namespace, name, &super::definition())
                .map_err(|error| match error {
                    TypeError::AlreadyExists => SearchError::IndexAlreadyExists {
                        index: name.to_string(),
                    },
                    other => SearchError::IllegalArgument {
                        reason: format!("catalog refused index container [{name}]: {other}"),
                    },
                })?
        };

        let mut normalized = normalized_settings(
            name,
            container,
            &settings,
            analysis_settings.as_ref(),
            &settings_body,
        );
        if let Some(descriptor) = &tsds {
            crate::timeseries::tsds::record(&mut normalized, descriptor);
        }
        let metadata = IndexMetadata {
            uuid: container,
            name: name.to_string(),
            namespace: self.namespace.clone(),
            settings: settings.clone(),
            settings_body: normalized,
            mapping,
            analysis,
            aliases: aliases.into_iter().collect(),
            state: IndexState::Open,
            generation: 1,
            mapping_generation: 1,
            created_version: self.options.version_band.number.clone(),
            needs_reindex: false,
            hidden,
            data_stream: data_stream.map(str::to_string),
            write_index,
        };

        save_row(self, container, &metadata)?;
        let handle = self.open_handle(container, metadata.clone()).await?;
        self.indices
            .write()
            .insert(name.to_string(), handle);
        Ok(metadata)
    }

    /// `DELETE /{index}`: data first, then the catalog binding.
    pub fn delete_index(&self, name: &str) -> Result<Value, SearchError> {
        let handle = self
            .indices
            .write()
            .remove(name)
            .ok_or_else(|| SearchError::IndexNotFound {
                index: name.to_string(),
            })?;
        let metadata = handle.metadata();
        {
            let mut catalog = self
                .catalog
                .write()
                .unwrap_or_else(|poison| poison.into_inner());
            crate::catalog_projection::delete_row(&mut catalog, metadata.uuid, super::META_ROW_KEY)
                .map_err(super::map_type_error)?;
            catalog
                .drop_container(&self.namespace, name)
                .map_err(super::map_type_error)?;
        }
        remove_index_data(
            self,
            metadata.uuid,
            metadata.uuid,
            metadata.settings.number_of_shards,
        )?;
        self.forget_index_vectors(metadata.uuid);
        Ok(json!({ "acknowledged": true }))
    }

    /// `PUT /{index}/_mapping`: additive merge, bumping the mapping generation.
    pub fn put_mapping(&self, name: &str, body: &Value) -> Result<Value, SearchError> {
        let handle = self.index(name)?;
        Self::ensure_open(&handle)?;
        let update = IndexMapping::from_json(body)?;
        let mut metadata = handle.metadata();
        crate::timeseries::validate::check_mapping_update(&metadata, &update)?;
        let merged = metadata.mapping.merged_with(&update)?;
        merged.validate()?;
        metadata.mapping = merged;
        metadata.generation = metadata.generation.saturating_add(1);
        metadata.mapping_generation = metadata.generation;
        save_row(self, metadata.uuid, &metadata)?;
        *handle.metadata.write() = metadata;
        Ok(json!({ "acknowledged": true }))
    }

    /// `POST /_aliases` / `PUT /{index}/_alias/{alias}` actions for one index.
    pub fn update_aliases(&self, name: &str, actions: &Value) -> Result<Value, SearchError> {
        let handle = self.index(name)?;
        Self::ensure_open(&handle)?;
        let actions = actions
            .as_object()
            .and_then(|object| object.get("actions"))
            .and_then(Value::as_array)
            .ok_or_else(|| SearchError::IllegalArgument {
                reason: "alias body must be {\"actions\": [...]}".into(),
            })?;
        let mut metadata = handle.metadata();
        for action in actions {
            let object = action.as_object().ok_or_else(|| SearchError::IllegalArgument {
                reason: "each alias action must be an object".into(),
            })?;
            for (verb, spec) in object {
                let spec = spec.as_object().ok_or_else(|| SearchError::IllegalArgument {
                    reason: format!("alias action [{verb}] must be an object"),
                })?;
                if let Some(index) = spec.get("index").and_then(Value::as_str) {
                    if index != name {
                        return Err(SearchError::IllegalArgument {
                            reason: format!(
                                "alias action [{verb}] targets index [{index}] but the route \
                                 names [{name}]"
                            ),
                        });
                    }
                }
                let alias = spec
                    .get("alias")
                    .and_then(Value::as_str)
                    .ok_or_else(|| SearchError::IllegalArgument {
                        reason: format!("alias action [{verb}] has no [alias]"),
                    })?;
                match verb.as_str() {
                    "add" => {
                        let mut alias_body = Map::new();
                        for (key, value) in spec {
                            if !matches!(key.as_str(), "index" | "alias") {
                                alias_body.insert(key.clone(), value.clone());
                            }
                        }
                        metadata
                            .aliases
                            .insert(alias.to_string(), Value::Object(alias_body));
                    }
                    "remove" => {
                        metadata.aliases.remove(alias);
                    }
                    other => {
                        return Err(SearchError::IllegalArgument {
                            reason: format!("alias action [{other}] is not add|remove"),
                        })
                    }
                }
            }
        }
        metadata.generation = metadata.generation.saturating_add(1);
        save_row(self, metadata.uuid, &metadata)?;
        *handle.metadata.write() = metadata;
        Ok(json!({ "acknowledged": true }))
    }

    /// `GET /{index}/_mapping/field/{field}`: the effective mapping of one field.
    pub fn mapping_of_field(&self, name: &str, field: &str) -> Result<Value, SearchError> {
        let handle = self.index(name)?;
        let metadata = handle.metadata();
        let (effective, mapper) =
            metadata
                .mapping
                .effective_field(field)
                .ok_or_else(|| SearchError::IllegalArgument {
                    reason: format!("field [{field}] is not mapped in index [{name}]"),
                })?;
        Ok(json!({
            name: {
                "mappings": {
                    effective: mapper.to_json(),
                }
            }
        }))
    }
}

/// The settings block `GET /{index}` returns. It is stored verbatim in the
/// catalog row, so a restart reproduces it exactly.
fn normalized_settings(
    name: &str,
    uuid: Uuid,
    settings: &IndexSettings,
    analysis: Option<&Value>,
    requested: &Value,
) -> Value {
    let refresh = match settings.refresh_interval {
        Some(interval) => format!("{}ms", interval.as_millis()),
        None => "-1".to_string(),
    };
    let created = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis().to_string())
        .unwrap_or_else(|_| "0".into());
    let mut index = json!({
        "number_of_shards": settings.number_of_shards,
        "number_of_replicas": settings.number_of_replicas,
        "refresh_interval": refresh,
        "max_result_window": settings.max_result_window,
        "creation_date": created,
        "uuid": uuid.to_string(),
        "provided_name": name,
    });
    if let Some(analysis) = analysis {
        index
            .as_object_mut()
            .expect("settings object")
            .insert("analysis".to_owned(), analysis.clone());
    }
    // `index.similarity` is kept verbatim: the scorer reads it on every search
    // (`bm25.k1`/`b`, and a non-BM25 similarity is refused by name there), so
    // dropping it would silently score with the defaults.
    if let Some(similarity) = requested
        .get("index")
        .and_then(|index| index.get("similarity"))
    {
        index
            .as_object_mut()
            .expect("settings object")
            .insert("similarity".to_owned(), similarity.clone());
    }
    // TSDS settings are validated before this point; keep the requested
    // `mode`/`routing_path`/`time_series` shape, and `record` adds the derived
    // `tsds` marker afterwards.
    for key in ["mode", "routing_path", "time_series"] {
        if let Some(value) = requested.get("index").and_then(|index| index.get(key)) {
            index
                .as_object_mut()
                .expect("settings object")
                .insert(key.to_owned(), value.clone());
        }
    }
    // Slow-log thresholds are dynamic settings a create body may declare; keep
    // them in the same nested shape the update path writes (`T247`).
    for stream in ["search", "indexing"] {
        if let Some(slowlog) = requested
            .get("index")
            .and_then(|index| index.get(stream))
            .and_then(|stream| stream.get("slowlog"))
        {
            let mut pairs = Vec::new();
            crate::index::settings::flatten_dotted(
                &format!("{stream}.slowlog"),
                slowlog,
                &mut pairs,
            );
            for (setting, value) in pairs {
                crate::index::settings::insert_path(
                    index.as_object_mut().expect("settings object"),
                    setting.split('.').collect::<Vec<_>>().as_slice(),
                    value,
                );
            }
        }
    }
    json!({ "index": index })
}

/// Refuse a declared datatype or time-series parameter this build does not
/// serve, naming the capability-matrix row instead of accepting and ignoring it.
fn refuse_later_fields(
    mapping: &IndexMapping,
    time_series: bool,
) -> Result<(), SearchError> {
    fn walk(
        prefix: &str,
        properties: &BTreeMap<String, FieldMapper>,
        time_series: bool,
    ) -> Result<(), SearchError> {
        for (name, mapper) in properties {
            let path = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}.{name}")
            };
            // A TSDS may declare a `histogram` metric even though histogram
            // payloads are not projected onto the scalar native path: the
            // index exists so the downsample refusal (`OS-D9-002`) can name
            // the field, and documents are validated by the TSDS hook.
            let histogram_metric = time_series
                && mapper.field_type == crate::mapping::FieldTypeId::Histogram;
            if !histogram_metric {
                if let crate::mapping::datatype::Availability::Later { row, .. } =
                    mapper.field_type.availability()
                {
                    return Err(SearchError::IllegalArgument {
                        reason: format!(
                            "mapping type [{}] on field [{path}] is declared but not served by \
                             this build; see the capability matrix row {row}",
                            mapper.declared_name()
                        ),
                    });
                }
            }
            walk(&path, &mapper.properties, time_series)?;
            walk(&path, &mapper.fields, time_series)?;
        }
        Ok(())
    }
    walk("", mapping.properties(), time_series)
}
