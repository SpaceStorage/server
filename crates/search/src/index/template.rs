//! Index and component templates (`T104`; FR-OS-207/208/209).
//!
//! Templates are stored as catalog rows in a reserved metadata container
//! (`.os-templates`) in the caller's namespace. They are never a search index,
//! they are excluded from `load_from_catalog`, and the reserved `.os-` prefix
//! cannot be used as an index name. Composition is deterministic: component
//! templates first in `composed_of` order, then the index template's own body,
//! then all matching index templates by ascending `priority`. Two templates at
//! the same priority that resolve to different bodies are a named conflict.

use std::collections::BTreeSet;

use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::error::SearchError;

use super::{IndexEngine, IndexState};

/// The reserved metadata container that carries templates.
pub const TEMPLATE_CONTAINER: &str = ".os-templates";
/// Row-key prefixes inside the metadata container.
const INDEX_TEMPLATE_PREFIX: &str = "index_template/";
const COMPONENT_TEMPLATE_PREFIX: &str = "component_template/";

fn template_name_is_valid(name: &str) -> bool {
    !name.is_empty()
        && !name
            .chars()
            .any(|ch| matches!(ch, '*' | '?' | ',' | '/' | '\\' | '"' | '<' | '>' | '|' | ' '))
}

fn empty_template() -> Value {
    json!({ "settings": {}, "mappings": {}, "aliases": {} })
}

fn as_object<'a>(value: &'a Value, what: &str) -> Result<&'a Map<String, Value>, SearchError> {
    value.as_object().ok_or_else(|| SearchError::IllegalArgument {
        reason: format!("{what} must be an object"),
    })
}

fn index_patterns(body: &Value) -> Result<Vec<String>, SearchError> {
    let object = as_object(body, "an index template")?;
    let patterns = object
        .get("index_patterns")
        .and_then(Value::as_array)
        .ok_or_else(|| SearchError::IllegalArgument {
            reason: "[index_patterns] must be an array of strings".into(),
        })?;
    let patterns: Vec<String> = patterns
        .iter()
        .map(|pattern| {
            pattern
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| SearchError::IllegalArgument {
                    reason: "[index_patterns] entries must be strings".into(),
                })
        })
        .collect::<Result<_, _>>()?;
    if patterns.is_empty() {
        return Err(SearchError::IllegalArgument {
            reason: "[index_patterns] must not be empty".into(),
        });
    }
    Ok(patterns)
}

fn priority(body: &Value) -> Result<i64, SearchError> {
    match as_object(body, "an index template")?.get("priority") {
        Some(value) => value
            .as_i64()
            .ok_or_else(|| SearchError::IllegalArgument {
                reason: "[priority] must be an integer".into(),
            }),
        None => Ok(0),
    }
}

fn composed_of(body: &Value) -> Result<Vec<String>, SearchError> {
    match as_object(body, "an index template")?.get("composed_of") {
        Some(value) => value
            .as_array()
            .ok_or_else(|| SearchError::IllegalArgument {
                reason: "[composed_of] must be an array of strings".into(),
            })?
            .iter()
            .map(|name| {
                name.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| SearchError::IllegalArgument {
                        reason: "[composed_of] entries must be strings".into(),
                    })
            })
            .collect(),
        None => Ok(Vec::new()),
    }
}

/// Deep-merge `source` into `target`; objects merge, scalars/arrays replace.
pub fn deep_merge(target: &mut Value, source: &Value) {
    match (target, source) {
        (Value::Object(target), Value::Object(source)) => {
            for (key, value) in source {
                match target.get_mut(key) {
                    Some(existing) => deep_merge(existing, value),
                    None => {
                        target.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (slot, source) => *slot = source.clone(),
    }
}

/// Merge one `template` object (`settings`/`mappings`/`aliases`) into `target`.
pub fn merge_template(target: &mut Value, source: &Value) {
    let Some(source) = source.as_object() else {
        return;
    };
    if !target.is_object() {
        *target = empty_template();
    }
    let target = target.as_object_mut().expect("object");
    for (key, value) in source {
        match target.get_mut(key) {
            Some(existing) => deep_merge(existing, value),
            None => {
                target.insert(key.clone(), value.clone());
            }
        }
    }
}

impl IndexEngine {
    fn template_container_id(&self) -> Result<Uuid, SearchError> {
        let name = TEMPLATE_CONTAINER;
        if let Ok(container) = self
            .catalog
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .describe(&self.namespace, name)
        {
            return Ok(container.id);
        }
        let mut catalog = self
            .catalog
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        match catalog.create_from_definition(&self.namespace, name, &super::definition()) {
            Ok(id) => Ok(id),
            Err(spacestorage_types::TypeError::AlreadyExists) => catalog
                .describe(&self.namespace, name)
                .map(|container| container.id)
                .map_err(|error| SearchError::IllegalArgument {
                    reason: format!("template container [{name}] is unavailable: {error}"),
                }),
            Err(error) => Err(SearchError::IllegalArgument {
                reason: format!("catalog refused template container [{name}]: {error}"),
            }),
        }
    }

    fn put_template_row(&self, key: &str, body: &Value) -> Result<(), SearchError> {
        let container = self.template_container_id()?;
        let bytes = serde_json::to_vec(body).map_err(|error| SearchError::CorruptSegment {
            section: "template".into(),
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
        .map_err(super::map_type_error)
    }

    fn template_row(&self, prefix: &str, name: &str) -> Result<Option<Value>, SearchError> {
        let container = match self
            .catalog
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .describe(&self.namespace, TEMPLATE_CONTAINER)
        {
            Ok(container) => container.id,
            Err(spacestorage_types::TypeError::NotFound) => return Ok(None),
            Err(error) => {
                return Err(SearchError::IllegalArgument {
                    reason: format!("template container lookup failed: {error}"),
                })
            }
        };
        let key = format!("{prefix}{name}");
        let bytes = {
            let catalog = self
                .catalog
                .read()
                .unwrap_or_else(|poison| poison.into_inner());
            catalog
                .get(container, &key)
                .map_err(super::map_type_error)?
                .map(|bytes| bytes.to_vec())
        };
        bytes
            .map(|bytes| {
                serde_json::from_slice(&bytes).map_err(|error| SearchError::CorruptSegment {
                    section: "template".into(),
                    detail: error.to_string(),
                })
            })
            .transpose()
    }

    fn template_rows(&self, prefix: &str) -> Result<Vec<(String, Value)>, SearchError> {
        let container = match self
            .catalog
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .describe(&self.namespace, TEMPLATE_CONTAINER)
        {
            Ok(container) => container.id,
            Err(spacestorage_types::TypeError::NotFound) => return Ok(Vec::new()),
            Err(error) => {
                return Err(SearchError::IllegalArgument {
                    reason: format!("template container lookup failed: {error}"),
                })
            }
        };
        let rows: Vec<(String, Vec<u8>)> = {
            let catalog = self
                .catalog
                .read()
                .unwrap_or_else(|poison| poison.into_inner());
            let mut rows = Vec::new();
            for key in catalog.keys(container).map_err(super::map_type_error)? {
                if let Some(name) = key.strip_prefix(prefix) {
                    if let Some(bytes) = catalog.get(container, &key).map_err(super::map_type_error)? {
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
                        section: "template".into(),
                        detail: error.to_string(),
                    })
            })
            .collect()
    }

    fn delete_template_row(&self, prefix: &str, name: &str) -> Result<bool, SearchError> {
        let container = self.template_container_id()?;
        let key = format!("{prefix}{name}");
        crate::catalog_projection::delete_row(
            &mut self
                .catalog
                .write()
                .unwrap_or_else(|poison| poison.into_inner()),
            container,
            &key,
        )
        .map_err(super::map_type_error)
    }

    /// Resolve one index's effective template body (`None` when none matches).
    pub(crate) fn resolve_template_for_index(
        &self,
        index: &str,
    ) -> Result<Option<Value>, SearchError> {
        let templates = self.template_rows(INDEX_TEMPLATE_PREFIX)?;
        let mut matches = Vec::new();
        for (name, body) in templates {
            let patterns = index_patterns(&body)?;
            if patterns.iter().any(|pattern| super::resolve::glob_matches(pattern, index)) {
                matches.push((name, body));
            }
        }
        if matches.is_empty() {
            return Ok(None);
        }
        self.compose_matches(matches, index).map(Some)
    }

    /// The resolved `template` body of one stored index template.
    pub(crate) fn index_template_body(&self, name: &str) -> Result<Option<Value>, SearchError> {
        let Some(body) = self.template_row(INDEX_TEMPLATE_PREFIX, name)? else {
            return Ok(None);
        };
        self.resolve_template_body(&body).map(Some)
    }

    /// The single composable template whose `data_stream` key matches `name`.
    ///
    /// A data stream may only be created by a template that declares
    /// `"data_stream": {}`. No match and more than one match are both refused by
    /// name, never guessed (`FR-OS-1001`).
    pub(crate) fn data_stream_template_for(
        &self,
        name: &str,
    ) -> Result<(String, Value), SearchError> {
        let mut matches: Vec<(String, Value)> = Vec::new();
        for (template_name, body) in self.template_rows(INDEX_TEMPLATE_PREFIX)? {
            if body.get("data_stream").is_none() {
                continue;
            }
            let patterns = index_patterns(&body)?;
            if patterns
                .iter()
                .any(|pattern| super::resolve::glob_matches(pattern, name))
            {
                matches.push((template_name, body));
            }
        }
        match matches.len() {
            0 => Err(SearchError::IllegalArgument {
                reason: format!(
                    "data stream [{name}] has no matching index template with a [data_stream] \
                     definition; create one with PUT /_index_template/{{name}}"
                ),
            }),
            1 => {
                let (template_name, body) = matches.pop().expect("one match");
                let resolved = self.resolve_template_body(&body)?;
                Ok((template_name, resolved))
            }
            _ => {
                let mut names: Vec<String> = matches.into_iter().map(|(name, _)| name).collect();
                names.sort();
                Err(SearchError::TemplateConflict {
                    pattern: name.to_string(),
                    first: names[0].clone(),
                    second: names[1].clone(),
                })
            }
        }
    }

    fn compose_matches(
        &self,
        matches: Vec<(String, Value)>,
        target: &str,
    ) -> Result<Value, SearchError> {
        let mut resolved: Vec<(i64, String, Value)> = Vec::new();
        for (name, body) in matches {
            let priority = priority(&body)?;
            let value = self.resolve_template_body(&body)?;
            resolved.push((priority, name, value));
        }
        resolved.sort_by(|left, right| {
            left.0
                .cmp(&right.0)
                .then_with(|| left.1.cmp(&right.1))
        });

        // Same priority, different body is a conflict, never a silent pick.
        for pair in resolved.windows(2) {
            if pair[0].0 == pair[1].0 && pair[0].2 != pair[1].2 {
                return Err(SearchError::TemplateConflict {
                    pattern: target.to_string(),
                    first: pair[0].1.clone(),
                    second: pair[1].1.clone(),
                });
            }
        }
        let mut merged = empty_template();
        for (_, _, value) in resolved {
            deep_merge(&mut merged, &value);
        }
        Ok(merged)
    }

    fn resolve_template_body(&self, body: &Value) -> Result<Value, SearchError> {
        let mut merged = empty_template();
        for component in composed_of(body)? {
            let Some(component_body) = self.template_row(COMPONENT_TEMPLATE_PREFIX, &component)?
            else {
                return Err(SearchError::ResourceNotFound {
                    kind: "component template".into(),
                    name: component,
                });
            };
            let template = component_body
                .get("template")
                .cloned()
                .unwrap_or_else(empty_template);
            merge_template(&mut merged, &template);
        }
        if let Some(template) = as_object(body, "an index template")?.get("template") {
            merge_template(&mut merged, template);
        }
        Ok(merged)
    }

    /// `PUT /_index_template/{name}`.
    pub fn put_index_template(&self, name: &str, body: &Value) -> Result<Value, SearchError> {
        if !template_name_is_valid(name) {
            return Err(SearchError::IllegalArgument {
                reason: format!("invalid index template name [{name}]"),
            });
        }
        let patterns = index_patterns(body)?;
        let priority = priority(body)?;
        let components = composed_of(body)?;
        for component in &components {
            self.template_row(COMPONENT_TEMPLATE_PREFIX, component)?
                .ok_or_else(|| SearchError::ResourceNotFound {
                    kind: "component template".into(),
                    name: component.clone(),
                })?;
        }
        let mut normalized = body.clone();
        let object = normalized.as_object_mut().expect("object");
        object.insert("index_patterns".into(), json!(patterns));
        object.insert("priority".into(), json!(priority));
        object.insert("composed_of".into(), json!(components));
        object
            .entry("template")
            .or_insert_with(empty_template);
        self.put_template_row(&format!("{INDEX_TEMPLATE_PREFIX}{name}"), &normalized)?;
        Ok(json!({ "acknowledged": true }))
    }

    /// `GET /_index_template[/{name}]`.
    pub fn index_templates_json(&self, name: Option<&str>) -> Result<Value, SearchError> {
        let rows = self.template_rows(INDEX_TEMPLATE_PREFIX)?;
        let mut selected = Vec::new();
        for (row_name, body) in rows {
            if let Some(pattern) = name {
                if !super::resolve::glob_matches(pattern, &row_name) {
                    continue;
                }
            }
            selected.push(json!({ "name": row_name, "index_template": body }));
        }
        if let Some(pattern) = name {
            if selected.is_empty() && !pattern.contains('*') && !pattern.contains('?') {
                return Err(SearchError::ResourceNotFound {
                    kind: "index template".into(),
                    name: pattern.to_string(),
                });
            }
        }
        Ok(json!({ "index_templates": selected }))
    }

    /// `DELETE /_index_template/{name}`.
    pub fn delete_index_template(&self, name: &str) -> Result<Value, SearchError> {
        if !self.delete_template_row(INDEX_TEMPLATE_PREFIX, name)? {
            return Err(SearchError::ResourceNotFound {
                kind: "index template".into(),
                name: name.to_string(),
            });
        }
        Ok(json!({ "acknowledged": true }))
    }

    /// `PUT /_component_template/{name}`.
    pub fn put_component_template(&self, name: &str, body: &Value) -> Result<Value, SearchError> {
        if !template_name_is_valid(name) {
            return Err(SearchError::IllegalArgument {
                reason: format!("invalid component template name [{name}]"),
            });
        }
        as_object(body, "a component template")?;
        self.put_template_row(
            &format!("{COMPONENT_TEMPLATE_PREFIX}{name}"),
            body,
        )?;
        Ok(json!({ "acknowledged": true }))
    }

    /// `GET /_component_template[/{name}]`.
    pub fn component_templates_json(&self, name: Option<&str>) -> Result<Value, SearchError> {
        let rows = self.template_rows(COMPONENT_TEMPLATE_PREFIX)?;
        let mut selected = Vec::new();
        for (row_name, body) in rows {
            if let Some(pattern) = name {
                if !super::resolve::glob_matches(pattern, &row_name) {
                    continue;
                }
            }
            selected.push(json!({ "name": row_name, "component_template": body }));
        }
        if let Some(pattern) = name {
            if selected.is_empty() && !pattern.contains('*') && !pattern.contains('?') {
                return Err(SearchError::ResourceNotFound {
                    kind: "component template".into(),
                    name: pattern.to_string(),
                });
            }
        }
        Ok(json!({ "component_templates": selected }))
    }

    /// `DELETE /_component_template/{name}`.
    pub fn delete_component_template(&self, name: &str) -> Result<Value, SearchError> {
        if !self.delete_template_row(COMPONENT_TEMPLATE_PREFIX, name)? {
            return Err(SearchError::ResourceNotFound {
                kind: "component template".into(),
                name: name.to_string(),
            });
        }
        Ok(json!({ "acknowledged": true }))
    }

    /// `POST /_index_template/_simulate_index/{index}`.
    pub fn simulate_index(&self, index: &str, body: &Value) -> Result<Value, SearchError> {
        let mut resolved = self
            .resolve_template_for_index(index)?
            .unwrap_or_else(empty_template);
        if let Some(template) = body.get("template") {
            merge_template(&mut resolved, template);
        }
        for key in ["settings", "mappings", "aliases"] {
            if let Some(value) = body.get(key) {
                let mut one = empty_template();
                one.as_object_mut()
                    .expect("object")
                    .insert(key.to_string(), value.clone());
                merge_template(&mut resolved, &one);
            }
        }
        Ok(json!({ "template": resolved }))
    }

    /// `POST /_index_template/_simulate` and `/{name}/_simulate`.
    pub fn simulate_template(
        &self,
        name: Option<&str>,
        body: &Value,
    ) -> Result<Value, SearchError> {
        let mut resolved = match name {
            Some(name) => {
                let stored = self
                    .template_row(INDEX_TEMPLATE_PREFIX, name)?
                    .ok_or_else(|| SearchError::ResourceNotFound {
                        kind: "index template".into(),
                        name: name.to_string(),
                    })?;
                self.resolve_template_body(&stored)?
            }
            None => {
                let patterns = match body.get("index_patterns") {
                    Some(value) => {
                        let patterns = value.as_array().ok_or_else(|| {
                            SearchError::IllegalArgument {
                                reason: "[index_patterns] must be an array of strings".into(),
                            }
                        })?;
                        patterns
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect::<Vec<_>>()
                    }
                    None => vec!["*".to_string()],
                };
                let stored = self.template_rows(INDEX_TEMPLATE_PREFIX)?;
                let matches = stored
                    .into_iter()
                    .filter(|(_, template)| {
                        index_patterns(template)
                            .map(|own| {
                                own.iter().any(|own| {
                                    patterns.iter().any(|wanted| {
                                        super::resolve::glob_matches(own, wanted)
                                            || super::resolve::glob_matches(wanted, own)
                                    })
                                })
                            })
                            .unwrap_or(false)
                    })
                    .collect::<Vec<_>>();
                if matches.is_empty() {
                    empty_template()
                } else {
                    self.compose_matches(matches, &patterns.join(","))?
                }
            }
        };
        if let Some(template) = body.get("template") {
            merge_template(&mut resolved, template);
        }
        for key in ["settings", "mappings", "aliases"] {
            if let Some(value) = body.get(key) {
                let mut one = empty_template();
                one.as_object_mut()
                    .expect("object")
                    .insert(key.to_string(), value.clone());
                merge_template(&mut resolved, &one);
            }
        }
        Ok(json!({ "template": resolved }))
    }

    /// Merge an index template body into a create request.
    pub(crate) fn apply_template_to_create(
        &self,
        template: &Value,
        request: &Map<String, Value>,
    ) -> Map<String, Value> {
        let mut effective = Map::new();
        for key in ["settings", "mappings", "aliases"] {
            if let Some(value) = template.get(key) {
                effective.insert(key.to_string(), value.clone());
            }
        }
        for key in ["settings", "mappings", "aliases"] {
            if let Some(value) = request.get(key) {
                match effective.get_mut(key) {
                    Some(existing) => deep_merge(existing, value),
                    None => {
                        effective.insert(key.to_string(), value.clone());
                    }
                }
            }
        }
        effective
    }
}

/// The union of every template name and component name (used by the unit test
/// and by a future `_cat/templates` row).
pub fn template_names(engine: &IndexEngine) -> Result<BTreeSet<String>, SearchError> {
    let mut names = BTreeSet::new();
    for (name, _) in engine.template_rows(INDEX_TEMPLATE_PREFIX)? {
        names.insert(format!("index/{name}"));
    }
    for (name, _) in engine.template_rows(COMPONENT_TEMPLATE_PREFIX)? {
        names.insert(format!("component/{name}"));
    }
    Ok(names)
}

/// A template row is only visible to the namespace that wrote it.
pub(crate) fn namespace_state(metadata: &super::IndexMetadata) -> IndexState {
    metadata.state
}
