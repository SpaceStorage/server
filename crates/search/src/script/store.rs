//! Stored scripts in the reserved `.os-scripts` container (`T173`;
//! `FR-OS-1310`, `FR-OS-1909`).
//!
//! A row is the request body verbatim (`{"script": {"lang", "source", ...}}`).
//! It is compiled once at `PUT` time, so a script that would not compile can
//! never be stored and an unknown id is refused by name at use time.

use std::collections::BTreeMap;

use serde_json::{json, Value};
use uuid::Uuid;

use crate::error::SearchError;
use crate::index::{map_type_error, IndexEngine};

use super::{Script, ScriptContext};

/// The reserved catalog container holding stored script rows.
pub const SCRIPT_CONTAINER: &str = ".os-scripts";
/// Row key prefix for one script.
pub const SCRIPT_PREFIX: &str = "script/";

/// The context a stored script is compiled for; `score` is the documented
/// default for `PUT /_scripts/{id}`.
pub fn context_from_query(text: Option<&str>) -> Result<ScriptContext, SearchError> {
    match text {
        None => Ok(ScriptContext::Score),
        Some(text) => super::parse_context(text).ok_or_else(|| SearchError::UnsupportedOperation {
            clause: format!("script_context_{text}"),
            detail: format!(
                "script context [{text}] is not query|score|aggregation|ingest|update"
            ),
        }),
    }
}

impl IndexEngine {
    fn script_container_id(&self) -> Result<Uuid, SearchError> {
        if let Ok(container) = self
            .catalog
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .describe(&self.namespace, SCRIPT_CONTAINER)
        {
            return Ok(container.id);
        }
        let mut catalog = self
            .catalog
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        match catalog.create_from_definition(
            &self.namespace,
            SCRIPT_CONTAINER,
            &crate::index::definition(),
        ) {
            Ok(id) => Ok(id),
            Err(spacestorage_types::TypeError::AlreadyExists) => catalog
                .describe(&self.namespace, SCRIPT_CONTAINER)
                .map(|container| container.id)
                .map_err(|error| SearchError::IllegalArgument {
                    reason: format!("script container [{SCRIPT_CONTAINER}] is unavailable: {error}"),
                }),
            Err(error) => Err(SearchError::IllegalArgument {
                reason: format!(
                    "catalog refused script container [{SCRIPT_CONTAINER}]: {error}"
                ),
            }),
        }
    }

    fn put_script_row(&self, id: &str, body: &Value) -> Result<(), SearchError> {
        let container = self.script_container_id()?;
        let bytes = serde_json::to_vec(body).map_err(|error| SearchError::CorruptSegment {
            section: "script".into(),
            detail: error.to_string(),
        })?;
        let key = format!("{SCRIPT_PREFIX}{id}");
        crate::catalog_projection::put_row(
            &mut self
                .catalog
                .write()
                .unwrap_or_else(|poison| poison.into_inner()),
            container,
            &key,
            bytes,
        )
        .map_err(map_type_error)
    }

    fn script_rows(&self) -> Result<Vec<(String, Value)>, SearchError> {
        let container = match self
            .catalog
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .describe(&self.namespace, SCRIPT_CONTAINER)
        {
            Ok(container) => container.id,
            Err(spacestorage_types::TypeError::NotFound) => return Ok(Vec::new()),
            Err(error) => {
                return Err(SearchError::IllegalArgument {
                    reason: format!("script container lookup failed: {error}"),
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
                if let Some(id) = key.strip_prefix(SCRIPT_PREFIX) {
                    if let Some(bytes) = catalog.get(container, &key).map_err(map_type_error)? {
                        rows.push((id.to_string(), bytes.to_vec()));
                    }
                }
            }
            rows
        };
        rows.into_iter()
            .map(|(id, bytes)| {
                serde_json::from_slice(&bytes)
                    .map(|body| (id, body))
                    .map_err(|error| SearchError::CorruptSegment {
                        section: "script".into(),
                        detail: error.to_string(),
                    })
            })
            .collect()
    }

    /// Load every stored script row, compiling each one.
    pub(crate) fn load_scripts(&self) -> Result<(), SearchError> {
        let mut registry: BTreeMap<String, Value> = BTreeMap::new();
        for (id, body) in self.script_rows()? {
            compile_script_body(&id, &body, ScriptContext::Score)?;
            registry.insert(id, body);
        }
        *self.scripts.write() = registry;
        Ok(())
    }

    /// `PUT|POST /_scripts/{id}`.
    pub fn put_script(
        &self,
        id: &str,
        body: &Value,
        context: ScriptContext,
    ) -> Result<Value, SearchError> {
        if id.is_empty() || id.len() > 255 || id.contains('/') {
            return Err(SearchError::IllegalArgument {
                reason: format!("script id [{id}] must be 1..=255 bytes without [/]"),
            });
        }
        compile_script_body(id, body, context)?;
        self.put_script_row(id, body)?;
        self.scripts.write().insert(id.to_string(), body.clone());
        Ok(json!({ "acknowledged": true }))
    }

    /// `GET /_scripts/{id}` — the stored body, `None` when absent.
    pub fn get_script(&self, id: &str) -> Option<Value> {
        self.scripts.read().get(id).cloned()
    }

    /// `DELETE /_scripts/{id}` — `false` when absent.
    pub fn delete_script(&self, id: &str) -> Result<bool, SearchError> {
        if !self.scripts.read().contains_key(id) {
            return Ok(false);
        }
        let container = self.script_container_id()?;
        let key = format!("{SCRIPT_PREFIX}{id}");
        crate::catalog_projection::delete_row(
            &mut self
                .catalog
                .write()
                .unwrap_or_else(|poison| poison.into_inner()),
            container,
            &key,
        )
        .map_err(map_type_error)?;
        self.scripts.write().remove(id);
        Ok(true)
    }
}

/// Compile the `script` member of a stored body; refuse a missing/unknown lang.
pub fn compile_script_body(
    id: &str,
    body: &Value,
    context: ScriptContext,
) -> Result<Script, SearchError> {
    let script = body
        .get("script")
        .ok_or_else(|| SearchError::IllegalArgument {
            reason: format!("script [{id}] body has no [script] member"),
        })?;
    Script::from_json(script, "/script", context)
}
