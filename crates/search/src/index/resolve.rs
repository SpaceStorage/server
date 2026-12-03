//! Index-expression resolution (`T108`; FR-OS-109/217; constitution IX).
//!
//! One resolver is used by every route that accepts an index expression:
//! comma lists, wildcards, `_all`, `-` exclusions, aliases, and
//! `expand_wildcards`. An expression that names another tenant namespace is
//! refused by name instead of being silently ignored.

use std::collections::BTreeSet;

use serde_json::{json, Map, Value};

use crate::error::SearchError;

use super::{IndexEngine, IndexState};

/// The `expand_wildcards` flag set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExpandWildcards {
    pub enabled: bool,
    pub open: bool,
    pub closed: bool,
    pub hidden: bool,
}

impl ExpandWildcards {
    pub const OPEN: Self = Self {
        enabled: true,
        open: true,
        closed: false,
        hidden: false,
    };
    pub const ALL: Self = Self {
        enabled: true,
        open: true,
        closed: true,
        hidden: true,
    };
    pub const NONE: Self = Self {
        enabled: false,
        open: false,
        closed: false,
        hidden: false,
    };

    pub fn parse(raw: &str) -> Result<Self, SearchError> {
        let mut flags = Self {
            enabled: true,
            open: false,
            closed: false,
            hidden: false,
        };
        for token in raw.split(',') {
            match token.trim() {
                "" => {}
                "none" => {
                    flags.enabled = false;
                    flags.open = false;
                    flags.closed = false;
                    flags.hidden = false;
                }
                "all" => {
                    flags.enabled = true;
                    flags.open = true;
                    flags.closed = true;
                    flags.hidden = true;
                }
                "open" => {
                    flags.enabled = true;
                    flags.open = true;
                }
                "closed" => {
                    flags.enabled = true;
                    flags.closed = true;
                }
                "hidden" => {
                    flags.enabled = true;
                    flags.hidden = true;
                }
                other => {
                    return Err(SearchError::IllegalArgument {
                        reason: format!(
                            "[expand_wildcards] accepts open|closed|hidden|none|all, got [{other}]"
                        ),
                    })
                }
            }
        }
        Ok(flags)
    }
}

impl Default for ExpandWildcards {
    fn default() -> Self {
        Self::OPEN
    }
}

/// How one expression is expanded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExpandOptions {
    pub expand_wildcards: ExpandWildcards,
    pub ignore_unavailable: bool,
    pub allow_no_indices: bool,
}

impl Default for ExpandOptions {
    fn default() -> Self {
        Self {
            expand_wildcards: ExpandWildcards::OPEN,
            ignore_unavailable: false,
            allow_no_indices: true,
        }
    }
}

/// A simple `*`/`?` glob matcher (the resolver's only wildcard grammar).
pub fn glob_matches(pattern: &str, value: &str) -> bool {
    if !pattern.contains('*') && !pattern.contains('?') {
        return pattern == value;
    }
    let pattern = pattern.as_bytes();
    let value = value.as_bytes();
    let mut pi = 0;
    let mut vi = 0;
    let mut star = None;
    let mut star_value = 0;
    while vi < value.len() {
        if pi < pattern.len() && (pattern[pi] == b'?' || pattern[pi] == value[vi]) {
            pi += 1;
            vi += 1;
        } else if pi < pattern.len() && pattern[pi] == b'*' {
            star = Some(pi);
            star_value = vi;
            pi += 1;
        } else if let Some(star_index) = star {
            pi = star_index + 1;
            star_value += 1;
            vi = star_value;
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == b'*' {
        pi += 1;
    }
    pi == pattern.len()
}

fn is_wildcard(token: &str) -> bool {
    token.contains('*') || token.contains('?')
}

fn is_hidden(engine: &IndexEngine, name: &str) -> bool {
    crate::lifecycle::hidden::is_hidden(engine, name)
}

fn allowed_by_flags(engine: &IndexEngine, name: &str, flags: ExpandWildcards) -> bool {
    let state = engine
        .index(name)
        .map(|handle| handle.metadata().state)
        .unwrap_or(IndexState::Open);
    let state_ok = match state {
        IndexState::Open => flags.open,
        IndexState::Closed => flags.closed,
    };
    let hidden_ok = !is_hidden(engine, name) || flags.hidden;
    state_ok && hidden_ok
}

fn cross_namespace(token: &str) -> bool {
    token.contains(':') || token.contains('/')
}

impl IndexEngine {
    /// Expand one index expression into real index names.
    pub fn resolve_names(
        &self,
        expression: &str,
        options: ExpandOptions,
    ) -> Result<Vec<String>, SearchError> {
        let all = self.index_names();
        let aliases: Vec<(String, Vec<String>)> = all
            .iter()
            .filter_map(|name| {
                let handle = self.index(name).ok()?;
                Some(handle.metadata().aliases.keys().cloned().collect::<Vec<_>>())
            })
            .flatten()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|alias| (alias.clone(), self.alias_indices(&alias)))
            .collect();

        let mut selected: BTreeSet<String> = BTreeSet::new();
        let mut excluded: BTreeSet<String> = BTreeSet::new();
        let tokens: Vec<&str> = expression
            .split(',')
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .collect();
        if tokens.is_empty() {
            return Err(SearchError::IllegalArgument {
                reason: "index expression is empty".into(),
            });
        }

        for token in tokens {
            if cross_namespace(token) {
                return Err(SearchError::CrossNamespace {
                    expression: token.to_string(),
                });
            }
            let (negative, token) = match token.strip_prefix('-') {
                Some(rest) => (true, rest),
                None => (false, token.strip_prefix('+').unwrap_or(token)),
            };
            if token.is_empty() || cross_namespace(token) {
                if token.is_empty() {
                    continue;
                }
                return Err(SearchError::CrossNamespace {
                    expression: token.to_string(),
                });
            }
            let mut hits: BTreeSet<String> = BTreeSet::new();

            if token == "_all" || is_wildcard(token) {
                let pattern = if token == "_all" { "*" } else { token };
                if options.expand_wildcards.enabled {
                    for name in &all {
                        if glob_matches(pattern, name)
                            && allowed_by_flags(self, name, options.expand_wildcards)
                        {
                            hits.insert(name.clone());
                        }
                    }
                    for (alias, targets) in &aliases {
                        if glob_matches(pattern, alias) {
                            for target in targets {
                                if allowed_by_flags(self, target, options.expand_wildcards) {
                                    hits.insert(target.clone());
                                }
                            }
                        }
                    }
                }
                if hits.is_empty() && !options.allow_no_indices && !negative {
                    return Err(SearchError::IllegalArgument {
                        reason: format!("no indices match [{token}]"),
                    });
                }
            } else if let Some(index) = all.iter().find(|name| name.as_str() == token) {
                // An explicitly named index resolves regardless of
                // `expand_wildcards`, matching the documented behaviour.
                let _ = index;
                hits.insert(token.to_string());
            } else if let Some((_, targets)) = aliases.iter().find(|(alias, _)| alias == token) {
                hits.extend(targets.iter().cloned());
            } else if !options.ignore_unavailable && !negative {
                return Err(SearchError::IndexNotFound {
                    index: token.to_string(),
                });
            }

            if negative {
                excluded.extend(hits);
            } else {
                selected.extend(hits);
            }
        }

        for name in excluded {
            selected.remove(&name);
        }
        if selected.is_empty() && !options.allow_no_indices {
            return Err(SearchError::IllegalArgument {
                reason: format!("no indices match [{expression}]"),
            });
        }
        Ok(selected.into_iter().collect())
    }

    /// `GET /_resolve/index/{expression}`.
    pub fn resolve_report(&self, expression: &str) -> Result<Value, SearchError> {
        let names = self.resolve_names(
            expression,
            ExpandOptions {
                expand_wildcards: ExpandWildcards::ALL,
                ignore_unavailable: true,
                allow_no_indices: true,
            },
        )?;
        let mut indices = Vec::new();
        let mut alias_rows = Vec::new();
        let mut seen_aliases: BTreeSet<String> = BTreeSet::new();
        for name in names {
            let metadata = self.index(&name)?.metadata();
            let mut attributes = Vec::new();
            match metadata.state {
                IndexState::Open => attributes.push("open"),
                IndexState::Closed => attributes.push("closed"),
            }
            if is_hidden(self, &name) {
                attributes.push("hidden");
            }
            indices.push(json!({
                "name": name,
                "attributes": attributes,
                "aliases": metadata.aliases.keys().collect::<Vec<_>>(),
            }));
            for (alias, body) in &metadata.aliases {
                if seen_aliases.insert(alias.clone()) {
                    let mut row = Map::new();
                    row.insert("name".into(), json!(alias));
                    row.insert("indices".into(), json!([name]));
                    if let Some(Value::Object(extra)) = Some(body) {
                        for (key, value) in extra {
                            row.insert(key.clone(), value.clone());
                        }
                    }
                    alias_rows.push(Value::Object(row));
                }
            }
        }
        let data_streams: Vec<Value> = self
            .data_streams()
            .into_iter()
            .filter(|def| {
                expression.split(',').any(|token| {
                    let token = token.trim().trim_start_matches(['+', '-']);
                    token == "_all" || glob_matches(token, &def.name) || token == def.name
                })
            })
            .map(|def| {
                json!({
                    "name": def.name,
                    "backing_indices": def.indices,
                    "timestamp_field": "@timestamp",
                })
            })
            .collect();
        Ok(json!({
            "indices": indices,
            "aliases": alias_rows,
            "data_streams": data_streams,
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, RwLock};

    use serde_json::json;
    use tempfile::TempDir;

    use spacestorage_storage::SyncMode;
    use spacestorage_types::ContainerCatalog;

    use crate::index::resolve::{ExpandOptions, ExpandWildcards};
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

    #[tokio::test]
    async fn wildcard_all_exclusion_alias_and_cross_namespace() {
        let dir = TempDir::new().unwrap();
        let engine = engine(&dir).await;
        for name in ["logs-2024", "logs-2025", "metrics", ".hidden"] {
            engine.create_index(name, &json!({})).await.unwrap();
        }
        engine
            .put_alias("logs-2024", "logs-current", &json!({}))
            .unwrap();

        let all = engine
            .resolve_names(
                "_all",
                ExpandOptions {
                    expand_wildcards: ExpandWildcards::ALL,
                    ignore_unavailable: false,
                    allow_no_indices: false,
                },
            )
            .unwrap();
        assert!(all.contains(&".hidden".to_string()));
        assert_eq!(all.len(), 4);

        let default = engine
            .resolve_names("_all", ExpandOptions::default())
            .unwrap();
        assert!(!default.contains(&".hidden".to_string()));
        assert_eq!(default.len(), 3);

        let logs = engine
            .resolve_names("logs-*", ExpandOptions::default())
            .unwrap();
        assert_eq!(logs, vec!["logs-2024", "logs-2025"]);

        let without = engine
            .resolve_names("logs-*,-logs-2025", ExpandOptions::default())
            .unwrap();
        assert_eq!(without, vec!["logs-2024"]);

        let alias = engine
            .resolve_names("logs-current", ExpandOptions::default())
            .unwrap();
        assert_eq!(alias, vec!["logs-2024"]);

        let error = engine
            .resolve_names("other:logs", ExpandOptions::default())
            .expect_err("cross namespace");
        assert_eq!(error.code(), "illegal_argument_exception");
        assert!(error.to_string().contains("other:logs"), "{error}");
    }
}
