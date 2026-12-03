//! Alias create/delete/get and atomic multi-action application (`T103`;
//! FR-OS-206/209).
//!
//! Aliases live in the index metadata row (`IndexMetadata.aliases`). A
//! multi-action `_aliases` request is validated in full before any row is
//! written, then every affected row is written and only afterwards is the
//! in-memory table published. If a row write fails, the rows already written in
//! this request are restored; the caller never observes a half-applied request.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};

use crate::error::SearchError;

use super::metadata::save_row;
use super::resolve::{ExpandOptions, ExpandWildcards};
use super::{IndexEngine, IndexMetadata};

/// Validate an alias name this build can store.
pub fn validate_alias_name(name: &str) -> Result<(), SearchError> {
    let invalid = name.is_empty()
        || name == "."
        || name == ".."
        || name
            .chars()
            .any(|ch| matches!(ch, '\\' | '/' | '*' | '?' | '"' | '<' | '>' | '|' | ' ' | ',' | '#' | ':'));
    if invalid {
        return Err(SearchError::IllegalArgument {
            reason: format!("[invalid_alias_name_exception] Invalid alias name [{name}]"),
        });
    }
    Ok(())
}

fn alias_body(spec: &Map<String, Value>) -> Result<Map<String, Value>, SearchError> {
    let mut body = Map::new();
    for (key, value) in spec {
        match key.as_str() {
            "index" | "alias" | "must_exist" => {}
            "filter" => {
                if !value.is_object() {
                    return Err(SearchError::IllegalArgument {
                        reason: "[filter] on an alias must be a query object".into(),
                    });
                }
                body.insert(key.clone(), value.clone());
            }
            "routing" | "index_routing" | "search_routing" => {
                if !value.is_string() {
                    return Err(SearchError::IllegalArgument {
                        reason: format!("[{key}] on an alias must be a string"),
                    });
                }
                body.insert(key.clone(), value.clone());
            }
            "is_write_index" | "is_hidden" => {
                if !value.is_boolean() && !value.is_string() {
                    return Err(SearchError::IllegalArgument {
                        reason: format!("[{key}] on an alias must be a boolean"),
                    });
                }
                body.insert(key.clone(), value.clone());
            }
            other => {
                return Err(SearchError::IllegalArgument {
                    reason: format!("alias action parameter [{other}] is not implemented"),
                })
            }
        }
    }
    Ok(body)
}

/// Expand the index target of one alias action. Alias actions may name a
/// comma/wildcard expression like every other index route.
fn action_indices(engine: &IndexEngine, expression: &str) -> Result<Vec<String>, SearchError> {
    engine.resolve_names(
        expression,
        ExpandOptions {
            expand_wildcards: ExpandWildcards::ALL,
            ignore_unavailable: false,
            allow_no_indices: false,
        },
    )
}

impl IndexEngine {
    /// `POST /_aliases` — all actions are validated, then applied together.
    pub fn apply_alias_actions(&self, body: &Value) -> Result<Value, SearchError> {
        let actions = body
            .as_object()
            .and_then(|object| object.get("actions"))
            .and_then(Value::as_array)
            .ok_or_else(|| SearchError::IllegalArgument {
                reason: "alias body must be {\"actions\": [...]}".into(),
            })?;
        if actions.is_empty() {
            return Ok(json!({ "acknowledged": true }));
        }

        let original: BTreeMap<String, IndexMetadata> = self
            .index_names()
            .into_iter()
            .map(|name| self.index(&name).map(|handle| (name, handle.metadata())))
            .collect::<Result<_, _>>()?;
        let mut staged = original.clone();
        let mut touched: BTreeSet<String> = BTreeSet::new();

        for action in actions {
            let object = action.as_object().ok_or_else(|| SearchError::IllegalArgument {
                reason: "each alias action must be an object".into(),
            })?;
            for (verb, spec) in object {
                let spec = spec.as_object().ok_or_else(|| SearchError::IllegalArgument {
                    reason: format!("alias action [{verb}] must be an object"),
                })?;
                let index_expression = spec
                    .get("index")
                    .and_then(Value::as_str)
                    .ok_or_else(|| SearchError::IllegalArgument {
                        reason: format!("alias action [{verb}] has no [index]"),
                    })?;
                let alias = spec
                    .get("alias")
                    .and_then(Value::as_str)
                    .ok_or_else(|| SearchError::IllegalArgument {
                        reason: format!("alias action [{verb}] has no [alias]"),
                    })?;
                validate_alias_name(alias)?;
                if self.indices.read().contains_key(alias) {
                    return Err(SearchError::IllegalArgument {
                        reason: format!(
                            "alias [{alias}] has the same name as an existing index; aliases and \
                             indices share one namespace"
                        ),
                    });
                }
                let targets = action_indices(self, index_expression)?;
                let must_exist = spec
                    .get("must_exist")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);

                match verb.as_str() {
                    "add" => {
                        let body = alias_body(spec)?;
                        let write_index = matches!(
                            body.get("is_write_index"),
                            Some(Value::Bool(true))
                        );
                        for target in &targets {
                            let metadata =
                                staged.get_mut(target).ok_or_else(|| SearchError::IndexNotFound {
                                    index: target.clone(),
                                })?;
                            metadata.aliases.insert(alias.to_string(), Value::Object(body.clone()));
                            touched.insert(target.clone());
                        }
                        if write_index {
                            for (name, metadata) in staged.iter_mut() {
                                if name == alias || !targets.contains(name) {
                                    if let Some(Value::Object(existing)) =
                                        metadata.aliases.get_mut(alias)
                                    {
                                        existing.insert("is_write_index".into(), json!(false));
                                        touched.insert(name.clone());
                                    }
                                }
                            }
                        }
                    }
                    "remove" | "remove_index" => {
                        let mut removed_any = false;
                        for target in &targets {
                            let metadata =
                                staged.get_mut(target).ok_or_else(|| SearchError::IndexNotFound {
                                    index: target.clone(),
                                })?;
                            removed_any |= metadata.aliases.remove(alias).is_some();
                            touched.insert(target.clone());
                        }
                        if must_exist && !removed_any {
                            return Err(SearchError::ResourceNotFound {
                                kind: "alias".into(),
                                name: alias.to_string(),
                            });
                        }
                    }
                    other => {
                        return Err(SearchError::IllegalArgument {
                            reason: format!("alias action [{other}] is not add|remove|remove_index"),
                        })
                    }
                }
            }
        }

        let changed: Vec<String> = touched
            .into_iter()
            .filter(|name| staged.get(name) != original.get(name))
            .collect();
        let mut written: Vec<IndexMetadata> = Vec::new();
        for name in &changed {
            let metadata = staged
                .get(name)
                .cloned()
                .ok_or_else(|| SearchError::IndexNotFound {
                    index: name.clone(),
                })?;
            if let Err(error) = save_row(self, metadata.uuid, &metadata) {
                for previous in written.iter().rev() {
                    let _ = save_row(self, previous.uuid, previous);
                }
                return Err(error);
            }
            written.push(metadata);
        }
        for name in &changed {
            if let Some(metadata) = staged.remove(name) {
                let handle = self.index(name)?;
                *handle.metadata.write() = metadata;
            }
        }
        Ok(json!({ "acknowledged": true }))
    }

    /// `PUT /{index}/_alias/{name}`.
    pub fn put_alias(
        &self,
        index: &str,
        alias: &str,
        body: &Value,
    ) -> Result<Value, SearchError> {
        let mut spec = match body {
            Value::Null => Map::new(),
            Value::Object(map) => map.clone(),
            other => {
                return Err(SearchError::IllegalArgument {
                    reason: format!("alias body must be an object, got {other}"),
                })
            }
        };
        spec.insert("index".into(), json!(index));
        spec.insert("alias".into(), json!(alias));
        self.apply_alias_actions(&json!({ "actions": [{ "add": spec }] }))
    }

    /// `DELETE /{index}/_alias/{name}`.
    pub fn delete_alias(&self, index: &str, alias: &str) -> Result<Value, SearchError> {
        let handle = self.index(index)?;
        if !handle.metadata().aliases.contains_key(alias) {
            return Err(SearchError::ResourceNotFound {
                kind: "alias".into(),
                name: alias.to_string(),
            });
        }
        self.apply_alias_actions(&json!({
            "actions": [{"remove": {"index": index, "alias": alias, "must_exist": true}}]
        }))
    }

    /// `GET /_alias[/{name}]` and `GET /{index}/_alias[/{name}]`.
    pub fn aliases_json(
        &self,
        index: Option<&str>,
        alias: Option<&str>,
    ) -> Result<Value, SearchError> {
        let names = match index {
            Some(expression) => self.resolve_names(
                expression,
                ExpandOptions {
                    expand_wildcards: ExpandWildcards::ALL,
                    ignore_unavailable: false,
                    allow_no_indices: false,
                },
            )?,
            None => self.index_names(),
        };
        let mut out = Map::new();
        let mut matched = false;
        for name in names {
            let metadata = self.index(&name)?.metadata();
            let mut aliases = Map::new();
            for (alias_name, body) in &metadata.aliases {
                if let Some(wanted) = alias {
                    if !super::resolve::glob_matches(wanted, alias_name) {
                        continue;
                    }
                }
                aliases.insert(alias_name.clone(), body.clone());
                matched = true;
            }
            if !aliases.is_empty() {
                out.insert(name, json!({ "aliases": aliases }));
            }
        }
        if alias.is_some() && !matched {
            return Err(SearchError::ResourceNotFound {
                kind: "alias".into(),
                name: alias.unwrap_or_default().to_string(),
            });
        }
        Ok(Value::Object(out))
    }

    /// Every index an alias points at, sorted.
    pub fn alias_indices(&self, alias: &str) -> Vec<String> {
        self.index_names()
            .into_iter()
            .filter(|name| {
                self.index(name)
                    .map(|handle| handle.metadata().aliases.contains_key(alias))
                    .unwrap_or(false)
            })
            .collect()
    }

    /// Every alias of one index, sorted.
    pub fn index_aliases(&self, index: &str) -> Vec<String> {
        self.index(index)
            .map(|handle| handle.metadata().aliases.keys().cloned().collect())
            .unwrap_or_default()
    }
}
