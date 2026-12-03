//! Object/nested/alias field graphs, dotted-path resolution and nested-document
//! isolation (`T022`, `FR-OS-405`/`FR-OS-407`).
//!
//! A mapping is a tree of [`FieldMapper`]s keyed by simple name. A path
//! (`author.name`, `title.keyword`) is resolved segment by segment through
//! `properties` and then `fields`. An `alias` resolves to its target and never
//! owns a column; an alias chain is refused. A `nested` field marks a boundary:
//! [`IndexMapping::nested_documents`] returns the nested objects of one parent
//! document so a reader cannot mix values across siblings.

use serde_json::Value;

use crate::error::SearchError;
use crate::mapping::IndexMapping;
use crate::mapping::FieldTypeId;
use crate::mapping::mapper::FieldMapper;

/// Resolve a dotted path through one field map.
fn lookup<'a>(
    properties: &'a std::collections::BTreeMap<String, FieldMapper>,
    segments: &[&str],
) -> Option<&'a FieldMapper> {
    let (first, rest) = segments.split_first()?;
    let mapper = properties.get(*first)?;
    if rest.is_empty() {
        return Some(mapper);
    }
    if !mapper.properties.is_empty() {
        if let Some(found) = lookup(&mapper.properties, rest) {
            return Some(found);
        }
    }
    if !mapper.fields.is_empty() {
        return lookup(&mapper.fields, rest);
    }
    None
}

impl IndexMapping {
    /// Resolve a dotted path to its mapper (multi-fields included).
    pub fn get(&self, path: &str) -> Option<&FieldMapper> {
        if path.is_empty() {
            return None;
        }
        let segments: Vec<&str> = path.split('.').collect();
        lookup(&self.properties, &segments)
    }

    /// Resolve a path through any aliases to the field that owns the data.
    ///
    /// Returns the effective path and mapper, or `None` when the path is
    /// unmapped or an alias chain does not terminate.
    pub fn effective_field(&self, path: &str) -> Option<(String, &FieldMapper)> {
        let mut current = path.to_string();
        for _ in 0..8 {
            let mapper = self.get(&current)?;
            match (&mapper.alias_path, mapper.field_type) {
                (Some(target), FieldTypeId::Alias) => current = target.clone(),
                _ => return Some((current, mapper)),
            }
        }
        None
    }

    /// Every leaf path, including multi-field paths (`title.keyword`).
    pub fn leaf_paths(&self) -> Vec<String> {
        fn walk(
            properties: &std::collections::BTreeMap<String, FieldMapper>,
            prefix: &str,
            out: &mut Vec<String>,
        ) {
            for (name, mapper) in properties {
                let path = if prefix.is_empty() {
                    name.clone()
                } else {
                    format!("{prefix}.{name}")
                };
                if mapper.field_type.is_object_like() {
                    if mapper.properties.is_empty() {
                        continue;
                    }
                    walk(&mapper.properties, &path, out);
                } else {
                    out.push(path.clone());
                }
                for (multi, child) in &mapper.fields {
                    out.push(format!("{path}.{multi}"));
                    if child.field_type.is_object_like() {
                        walk(&child.properties, &format!("{path}.{multi}"), out);
                    }
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.properties, "", &mut out);
        out.sort();
        out
    }

    /// Every `nested` path in the mapping.
    pub fn nested_paths(&self) -> Vec<String> {
        fn walk(
            properties: &std::collections::BTreeMap<String, FieldMapper>,
            prefix: &str,
            out: &mut Vec<String>,
        ) {
            for (name, mapper) in properties {
                let path = if prefix.is_empty() {
                    name.clone()
                } else {
                    format!("{prefix}.{name}")
                };
                if mapper.field_type == FieldTypeId::Nested {
                    out.push(path.clone());
                }
                walk(&mapper.properties, &path, out);
                walk(&mapper.fields, &path, out);
            }
        }
        let mut out = Vec::new();
        walk(&self.properties, "", &mut out);
        out.sort();
        out
    }

    /// The nearest enclosing `nested` path of a field, if any.
    pub fn nested_ancestor(&self, path: &str) -> Option<String> {
        self.nested_paths()
            .into_iter()
            .filter(|nested| {
                path == nested
                    || path
                        .strip_prefix(nested)
                        .is_some_and(|rest| rest.starts_with('.'))
            })
            .max_by_key(|nested| nested.len())
    }

    /// Validate alias targets and the field graph.
    ///
    /// Refuses an alias whose target is absent, an alias to an alias, an alias
    /// to an `object`/`nested` field, and an alias that points at itself.
    pub fn validate(&self) -> Result<(), SearchError> {
        fn walk(
            properties: &std::collections::BTreeMap<String, FieldMapper>,
            prefix: &str,
            root: &IndexMapping,
            errors: &mut Vec<SearchError>,
        ) {
            for (name, mapper) in properties {
                let path = if prefix.is_empty() {
                    name.clone()
                } else {
                    format!("{prefix}.{name}")
                };
                if mapper.field_type == FieldTypeId::Alias {
                    let target = mapper.alias_path.as_deref().unwrap_or_default();
                    let pointer = format!("/properties/{}", path.replace('.', "/properties/"));
                    if target == path {
                        errors.push(SearchError::MappingParseError {
                            pointer: format!("{pointer}/path"),
                            detail: "an alias cannot point at itself".into(),
                        });
                        continue;
                    }
                    match root.get(target) {
                        None => errors.push(SearchError::MappingParseError {
                            pointer: format!("{pointer}/path"),
                            detail: format!("alias target [{target}] is not a mapped field"),
                        }),
                        Some(found) if found.field_type == FieldTypeId::Alias => {
                            errors.push(SearchError::MappingParseError {
                                pointer: format!("{pointer}/path"),
                                detail: format!(
                                    "alias target [{target}] is itself an alias; alias chains are refused"
                                ),
                            });
                        }
                        Some(found) if found.field_type.is_object_like() => {
                            errors.push(SearchError::MappingParseError {
                                pointer: format!("{pointer}/path"),
                                detail: format!(
                                    "alias target [{target}] is a {} field; an alias must point at a leaf",
                                    found.field_type
                                ),
                            });
                        }
                        Some(_) => {}
                    }
                }
                walk(&mapper.properties, &path, root, errors);
                walk(&mapper.fields, &path, root, errors);
            }
        }
        let mut errors = Vec::new();
        walk(&self.properties, "", self, &mut errors);
        errors.into_iter().next().map_or(Ok(()), Err)?;
        crate::mapping::validate::validate_mapping(self)
    }

    /// The nested objects of one `_source` document at a nested `path`.
    ///
    /// Each returned object is one nested document; values never cross the
    /// sibling boundary. An unmapped/non-nested path yields an empty list.
    pub fn nested_documents<'a>(&self, source: &'a Value, path: &str) -> Vec<&'a Value> {
        let Some(field) = self.get(path) else {
            return Vec::new();
        };
        if field.field_type != FieldTypeId::Nested {
            return Vec::new();
        }
        let mut current: Vec<&Value> = vec![source];
        for segment in path.split('.') {
            let mut next = Vec::new();
            for value in current {
                match value {
                    Value::Object(map) => {
                        if let Some(child) = map.get(segment) {
                            next.push(child);
                        }
                    }
                    Value::Array(items) => {
                        for item in items {
                            if let Value::Object(map) = item {
                                if let Some(child) = map.get(segment) {
                                    next.push(child);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            current = next;
        }
        let mut documents = Vec::new();
        for value in current {
            match value {
                Value::Array(items) => {
                    documents.extend(items.iter().filter(|item| item.is_object()));
                }
                Value::Object(_) => documents.push(value),
                _ => {}
            }
        }
        documents
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mapping::IndexMapping;

    fn mapping(json: &str) -> IndexMapping {
        IndexMapping::from_json(&serde_json::from_str(json).unwrap()).unwrap()
    }

    /// T022: dotted paths resolve through objects and multi-fields.
    #[test]
    fn dotted_paths_resolve_through_objects_and_multi_fields() {
        let index = mapping(
            r#"{"properties": {
                "author": {"type": "object", "properties": {
                    "name": {"type": "keyword"},
                    "address": {"properties": {"city": {"type": "keyword"}}}
                }},
                "title": {"type": "text", "fields": {"raw": {"type": "keyword"}}},
                "tags": {"type": "keyword"}
            }}"#,
        );
        assert_eq!(
            index.get("author.name").unwrap().field_type,
            FieldTypeId::Keyword
        );
        assert_eq!(
            index.get("author.address.city").unwrap().field_type,
            FieldTypeId::Keyword
        );
        assert_eq!(
            index.get("title.raw").unwrap().field_type,
            FieldTypeId::Keyword
        );
        assert!(index.get("author.missing").is_none());
        assert!(index.get("nope").is_none());
        assert!(index.get("").is_none());

        assert_eq!(
            index.leaf_paths(),
            vec![
                "author.address.city",
                "author.name",
                "tags",
                "title",
                "title.raw"
            ]
        );
        index.validate().expect("valid mapping");
    }

    /// T022: alias targets are validated and resolved.
    #[test]
    fn aliases_resolve_and_invalid_targets_are_refused() {
        let index = mapping(
            r#"{"properties": {
                "title": {"type": "text"},
                "headline": {"type": "alias", "path": "title"}
            }}"#,
        );
        let (path, mapper) = index.effective_field("headline").unwrap();
        assert_eq!(path, "title");
        assert_eq!(mapper.field_type, FieldTypeId::Text);
        index.validate().expect("valid alias");

        for (json, needle) in [
            (
                r#"{"properties": {"a": {"type": "alias", "path": "missing"}}}"#,
                "not a mapped field",
            ),
            (
                r#"{"properties": {
                    "a": {"type": "alias", "path": "b"},
                    "b": {"type": "alias", "path": "a"}
                }}"#,
                "itself an alias",
            ),
            (
                r#"{"properties": {
                    "a": {"type": "alias", "path": "a"}
                }}"#,
                "point at itself",
            ),
            (
                r#"{"properties": {
                    "obj": {"properties": {"x": {"type": "keyword"}}},
                    "a": {"type": "alias", "path": "obj"}
                }}"#,
                "must point at a leaf",
            ),
        ] {
            let index = mapping(json);
            let error = index.validate().unwrap_err();
            assert!(error.to_string().contains(needle), "{json}: {error}");
            assert_eq!(error.code(), "mapper_parsing_exception");
        }
        // An unresolvable alias chain cannot terminate.
        let index = mapping(
            r#"{"properties": {
                "a": {"type": "alias", "path": "b"},
                "b": {"type": "alias", "path": "a"}
            }}"#,
        );
        assert!(index.effective_field("a").is_none());
    }

    /// T022: nested documents are isolated from their siblings on read.
    #[test]
    fn nested_documents_are_isolated() {
        let index = mapping(
            r#"{"properties": {
                "comments": {"type": "nested", "properties": {
                    "author": {"type": "keyword"},
                    "votes": {"type": "integer"}
                }},
                "title": {"type": "text"}
            }}"#,
        );
        assert_eq!(index.nested_paths(), vec!["comments"]);
        assert_eq!(
            index.nested_ancestor("comments.author").as_deref(),
            Some("comments")
        );
        assert!(index.nested_ancestor("title").is_none());

        let source: Value = serde_json::from_str(
            r#"{
                "title": "hello",
                "comments": [
                    {"author": "ada", "votes": 2},
                    {"author": "grace", "votes": 1}
                ]
            }"#,
        )
        .unwrap();
        let documents = index.nested_documents(&source, "comments");
        assert_eq!(documents.len(), 2);
        assert_eq!(documents[0]["author"], "ada");
        assert_eq!(documents[1]["votes"], 1);

        // A non-nested path has no nested documents, even when it holds objects.
        assert!(index.nested_documents(&source, "title").is_empty());
        assert!(index.nested_documents(&source, "absent").is_empty());

        // A single nested object is one nested document.
        let single: Value =
            serde_json::from_str(r#"{"comments": {"author": "linus", "votes": 9}}"#).unwrap();
        let documents = index.nested_documents(&single, "comments");
        assert_eq!(documents.len(), 1);
        assert_eq!(documents[0]["author"], "linus");
    }

    #[test]
    fn nested_under_nested_is_an_allowed_graph() {
        let index = mapping(
            r#"{"properties": {
                "a": {"type": "nested", "properties": {
                    "b": {"type": "nested", "properties": {
                        "c": {"type": "keyword"}
                    }}
                }}
            }}"#,
        );
        index.validate().unwrap();
        assert_eq!(index.nested_paths(), vec!["a", "a.b"]);
        assert_eq!(index.nested_ancestor("a.b.c").as_deref(), Some("a.b"));
    }
}
