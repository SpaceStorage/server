//! Pipeline definitions and their catalog rows (`T167`; `FR-OS-1101`,
//! `FR-OS-1109`).
//!
//! A pipeline is stored as one row in the reserved `.os-ingest` container, keyed
//! `pipeline/{id}`, and parsed into [`PipelineDefinition`] at write time. The
//! registry is loaded before any index opens, so `?pipeline=` and
//! `index.default_pipeline` keep working across a restart.
//!
//! Refused at creation, naming the element: an unknown processor type, an
//! invalid processor parameter, a `pipeline` processor naming a missing
//! pipeline, and a nested reference that would form a cycle.

use std::sync::Arc;

use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::error::SearchError;
use crate::index::{map_type_error, IndexEngine};

use super::processor::{
    parse_processors, Processor, EXTERNAL_PROCESSORS, PROCESSORS,
};

/// The reserved catalog container holding ingest pipeline rows.
pub const INGEST_CONTAINER: &str = ".os-ingest";
/// Row key prefix for one pipeline.
pub const PIPELINE_PREFIX: &str = "pipeline/";

/// One stored pipeline, already validated and compiled.
#[derive(Debug, Clone)]
pub struct PipelineDefinition {
    pub name: String,
    pub description: Option<String>,
    pub version: Option<u64>,
    pub meta: Option<Value>,
    pub processors: Vec<Processor>,
    pub on_failure: Vec<Processor>,
}

impl PipelineDefinition {
    /// Parse the documented pipeline body (`description`, `version`, `_meta`,
    /// `processors`, `on_failure`).
    pub fn from_json(name: &str, body: &Value) -> Result<Self, SearchError> {
        validate_pipeline_name(name)?;
        let object = body.as_object().ok_or_else(|| SearchError::IllegalArgument {
            reason: format!("pipeline [{name}] body must be an object"),
        })?;
        const ALLOWED: &[&str] = &["description", "version", "_meta", "processors", "on_failure"];
        for key in object.keys() {
            if !ALLOWED.contains(&key.as_str()) {
                return Err(SearchError::IllegalArgument {
                    reason: format!("unknown pipeline field [{key}] for pipeline [{name}]"),
                });
            }
        }
        let description = match object.get("description") {
            Some(Value::String(text)) => Some(text.clone()),
            Some(_) => {
                return Err(SearchError::IllegalArgument {
                    reason: format!("pipeline [{name}] [description] must be a string"),
                })
            }
            None => None,
        };
        let version = match object.get("version") {
            Some(Value::Number(number)) => number.as_u64(),
            Some(_) => {
                return Err(SearchError::IllegalArgument {
                    reason: format!("pipeline [{name}] [version] must be a non-negative integer"),
                })
            }
            None => None,
        };
        let processors = object
            .get("processors")
            .ok_or_else(|| SearchError::IllegalArgument {
                reason: format!("pipeline [{name}] has no [processors]"),
            })?;
        if !processors.is_array() {
            return Err(SearchError::IllegalArgument {
                reason: format!("pipeline [{name}] [processors] must be an array"),
            });
        }
        let processors = parse_processors(processors, None)?;
        let on_failure = match object.get("on_failure") {
            Some(body) => parse_processors(body, None)?,
            None => Vec::new(),
        };
        Ok(Self {
            name: name.to_string(),
            description,
            version,
            meta: object.get("_meta").cloned(),
            processors,
            on_failure,
        })
    }

    /// The body a `GET /_ingest/pipeline/{id}` returns.
    pub fn to_json(&self) -> Value {
        let mut body = Map::new();
        if let Some(description) = &self.description {
            body.insert("description".into(), json!(description));
        }
        if let Some(version) = self.version {
            body.insert("version".into(), json!(version));
        }
        if let Some(meta) = &self.meta {
            body.insert("_meta".into(), meta.clone());
        }
        body.insert(
            "processors".into(),
            Value::Array(self.processors.iter().map(processor_json).collect()),
        );
        if !self.on_failure.is_empty() {
            body.insert(
                "on_failure".into(),
                Value::Array(self.on_failure.iter().map(processor_json).collect()),
            );
        }
        Value::Object(body)
    }

    /// Nested pipeline names a `pipeline` processor references.
    pub fn nested_pipelines(&self) -> Vec<String> {
        let mut names = Vec::new();
        collect_nested(&self.processors, &mut names);
        names
    }
}

fn collect_nested(processors: &[Processor], names: &mut Vec<String>) {
    for processor in processors {
        if processor.kind == "pipeline" {
            if let Some(name) = processor.config.get("name").and_then(Value::as_str) {
                names.push(name.to_string());
            }
        }
        collect_nested(&processor.on_failure, names);
    }
}

fn processor_json(processor: &Processor) -> Value {
    let mut body = Map::new();
    body.insert(
        processor.kind.to_string(),
        Value::Object(processor.config.clone()),
    );
    if let Some(tag) = &processor.tag {
        body.insert("tag".into(), json!(tag));
    }
    if let Some(description) = &processor.description {
        body.insert("description".into(), json!(description));
    }
    if processor.ignore_failure {
        body.insert("ignore_failure".into(), json!(true));
    }
    if let Some(condition) = &processor.condition {
        body.insert(
            "if".into(),
            json!({ "source": condition.source(), "lang": "spacescript" }),
        );
    }
    if !processor.on_failure.is_empty() {
        body.insert(
            "on_failure".into(),
            Value::Array(processor.on_failure.iter().map(processor_json).collect()),
        );
    }
    Value::Object(body)
}

/// Refuse a pipeline id the catalog cannot key (`FR-OS-1109`).
pub fn validate_pipeline_name(name: &str) -> Result<(), SearchError> {
    if name.is_empty() || name.len() > 255 {
        return Err(SearchError::IllegalArgument {
            reason: "a pipeline id must be 1..=255 bytes".into(),
        });
    }
    if name.starts_with('_') || name.contains('/') || name.contains('\\') {
        return Err(SearchError::IllegalArgument {
            reason: format!("pipeline id [{name}] must not start with [_] or contain [/]"),
        });
    }
    Ok(())
}

/// Refuse a body that names a processor this build cannot execute, naming it.
pub fn check_processor_availability(body: &Value) -> Result<(), SearchError> {
    let Some(object) = body.as_object() else {
        return Ok(());
    };
    let Some(processors) = object.get("processors").and_then(Value::as_array) else {
        return Ok(());
    };
    for processor in processors {
        let Some(entry) = processor.as_object() else {
            continue;
        };
        for key in entry.keys() {
            if EXTERNAL_PROCESSORS.contains(&key.as_str()) {
                return Err(SearchError::UnsupportedOperation {
                    clause: format!("ingest_processor_{key}"),
                    detail: format!(
                        "processor [{key}] needs an external data source this build does not \
                         ship; it is a documented boundary (FR-OS-1910)"
                    ),
                });
            }
            if !PROCESSORS.contains(&key.as_str()) && !is_common_key(key) {
                return Err(SearchError::IllegalArgument {
                    reason: format!(
                        "unknown processor [{key}]; the registered set is {}",
                        PROCESSORS.join(", ")
                    ),
                });
            }
        }
    }
    Ok(())
}

fn is_common_key(key: &str) -> bool {
    matches!(key, "tag" | "description" | "if" | "ignore_failure" | "on_failure")
}

impl IndexEngine {
    fn ingest_container_id(&self) -> Result<Uuid, SearchError> {
        if let Ok(container) = self
            .catalog
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .describe(&self.namespace, INGEST_CONTAINER)
        {
            return Ok(container.id);
        }
        let mut catalog = self
            .catalog
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        match catalog.create_from_definition(
            &self.namespace,
            INGEST_CONTAINER,
            &crate::index::definition(),
        ) {
            Ok(id) => Ok(id),
            Err(spacestorage_types::TypeError::AlreadyExists) => catalog
                .describe(&self.namespace, INGEST_CONTAINER)
                .map(|container| container.id)
                .map_err(|error| SearchError::IllegalArgument {
                    reason: format!("ingest container [{INGEST_CONTAINER}] is unavailable: {error}"),
                }),
            Err(error) => Err(SearchError::IllegalArgument {
                reason: format!(
                    "catalog refused ingest container [{INGEST_CONTAINER}]: {error}"
                ),
            }),
        }
    }

    fn put_ingest_row(&self, key: &str, body: &Value) -> Result<(), SearchError> {
        let container = self.ingest_container_id()?;
        let bytes = serde_json::to_vec(body).map_err(|error| SearchError::CorruptSegment {
            section: "ingest".into(),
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

    fn ingest_rows(&self) -> Result<Vec<(String, Value)>, SearchError> {
        let container = match self
            .catalog
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .describe(&self.namespace, INGEST_CONTAINER)
        {
            Ok(container) => container.id,
            Err(spacestorage_types::TypeError::NotFound) => return Ok(Vec::new()),
            Err(error) => {
                return Err(SearchError::IllegalArgument {
                    reason: format!("ingest container lookup failed: {error}"),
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
                if let Some(name) = key.strip_prefix(PIPELINE_PREFIX) {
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
                        section: "ingest".into(),
                        detail: error.to_string(),
                    })
            })
            .collect()
    }

    fn delete_ingest_row(&self, key: &str) -> Result<bool, SearchError> {
        let container = self.ingest_container_id()?;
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

    /// Load every pipeline row into the registry. Called by
    /// `load_from_catalog` before any index is opened.
    pub(crate) fn load_ingest(&self) -> Result<(), SearchError> {
        let mut registry = std::collections::BTreeMap::new();
        for (name, body) in self.ingest_rows()? {
            let definition = PipelineDefinition::from_json(&name, &body)?;
            registry.insert(name, Arc::new(definition));
        }
        self.check_pipeline_graph(&registry, None)?;
        *self.pipelines.write() = registry;
        Ok(())
    }

    /// Refuse a graph that references a missing pipeline or contains a cycle.
    fn check_pipeline_graph(
        &self,
        registry: &std::collections::BTreeMap<String, Arc<PipelineDefinition>>,
        new_name: Option<&str>,
    ) -> Result<(), SearchError> {
        let mut visiting = Vec::new();
        for name in registry.keys() {
            self.walk_pipeline(registry, name, &mut visiting, new_name)?;
        }
        Ok(())
    }

    fn walk_pipeline(
        &self,
        registry: &std::collections::BTreeMap<String, Arc<PipelineDefinition>>,
        name: &str,
        visiting: &mut Vec<String>,
        new_name: Option<&str>,
    ) -> Result<(), SearchError> {
        if visiting.iter().any(|seen| seen == name) {
            let mut path = visiting.clone();
            path.push(name.to_string());
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "circular pipeline reference: {}",
                    path.join(" -> ")
                ),
            });
        }
        let Some(definition) = registry.get(name) else {
            return Err(SearchError::IllegalArgument {
                reason: match new_name {
                    Some(owner) => format!(
                        "pipeline [{owner}] references unknown pipeline [{name}]"
                    ),
                    None => format!("pipeline [{name}] is referenced but does not exist"),
                },
            });
        };
        visiting.push(name.to_string());
        for nested in definition.nested_pipelines() {
            self.walk_pipeline(registry, &nested, visiting, new_name)?;
        }
        visiting.pop();
        Ok(())
    }

    /// `PUT /_ingest/pipeline/{id}`.
    pub fn put_pipeline(&self, name: &str, body: &Value) -> Result<Value, SearchError> {
        validate_pipeline_name(name)?;
        check_processor_availability(body)?;
        let definition = PipelineDefinition::from_json(name, body)?;
        {
            let registry = self.pipelines.read();
            let mut candidate = registry.clone();
            candidate.insert(name.to_string(), Arc::new(definition.clone()));
            self.check_pipeline_graph(&candidate, Some(name))?;
        }
        self.put_ingest_row(&format!("{PIPELINE_PREFIX}{name}"), body)?;
        self.pipelines
            .write()
            .insert(name.to_string(), Arc::new(definition));
        Ok(json!({
            "acknowledged": true,
        }))
    }

    /// `GET /_ingest/pipeline/{id}` — `None` when it does not exist.
    pub fn get_pipeline(&self, name: &str) -> Option<Arc<PipelineDefinition>> {
        self.pipelines.read().get(name).cloned()
    }

    /// `GET /_ingest/pipeline` — every stored pipeline, sorted by id.
    pub fn list_pipelines(&self) -> Vec<Arc<PipelineDefinition>> {
        self.pipelines.read().values().cloned().collect()
    }

    /// `DELETE /_ingest/pipeline/{id}` — `false` when it did not exist.
    pub fn delete_pipeline(&self, name: &str) -> Result<bool, SearchError> {
        validate_pipeline_name(name)?;
        if !self.pipelines.read().contains_key(name) {
            return Ok(false);
        }
        self.delete_ingest_row(&format!("{PIPELINE_PREFIX}{name}"))?;
        self.pipelines.write().remove(name);
        Ok(true)
    }

    /// A snapshot of the registry, so one request runs against one version.
    pub(crate) fn pipeline_snapshot(
        &self,
    ) -> Arc<std::collections::BTreeMap<String, Arc<PipelineDefinition>>> {
        let registry = self.pipelines.read();
        let mut snapshot = std::collections::BTreeMap::new();
        for (name, definition) in registry.iter() {
            snapshot.insert(name.clone(), definition.clone());
        }
        Arc::new(snapshot)
    }
}
