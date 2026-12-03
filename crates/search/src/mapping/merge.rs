//! Additive mapping update validation (`T020`/`T074`, `FR-OS-411`/`FR-OS-412`).
//!
//! A mapping update may add fields, add multi-fields and add dynamic templates.
//! It may not change a field's type, analyzer, normalizer or any structural
//! parameter: those are incompatible changes that require reindexing into a new
//! container through the `010` transform, and the refusal names the field, both
//! values and that transform ([`SearchError::MappingConflict`]).
//!
//! Additive parameters (`ignore_above`, `null_value`, `copy_to`, per-field
//! `meta`) are refinements and are accepted. The index-level `_meta` object is
//! merged recursively, key by key, never replaced wholesale.

use std::collections::BTreeMap;
use std::fmt::Display;

use serde_json::{Map, Value};

use crate::error::SearchError;
use crate::mapping::IndexMapping;
use crate::mapping::mapper::FieldMapper;

impl IndexMapping {
    /// Merge an update mapping into this one, returning the new mapping.
    ///
    /// `self` is unchanged when the update is refused.
    pub fn merged_with(&self, update: &IndexMapping) -> Result<IndexMapping, SearchError> {
        let mut merged = self.clone();
        if let Some(dynamic) = update.dynamic_override() {
            merged.set_dynamic(dynamic);
        }
        if let Some(meta) = update.meta() {
            let mut combined = merged.meta().cloned().unwrap_or(Value::Object(Map::new()));
            merge_meta(&mut combined, meta);
            merged.set_meta(Some(combined));
        }
        for (name, requested) in update.properties() {
            match merged.properties_mut().get_mut(name) {
                Some(existing) => merge_mapper(existing, requested, name)?,
                None => {
                    merged.properties_mut().insert(name.clone(), requested.clone());
                }
            }
        }
        for template in update.dynamic_templates() {
            match merged
                .dynamic_templates()
                .iter()
                .find(|existing| existing.name == template.name)
            {
                Some(existing) if existing.body == template.body => {}
                Some(_) => {
                    return Err(SearchError::MappingParseError {
                        pointer: format!("/dynamic_templates/{}", template.name),
                        detail: "a dynamic template with this name already exists with a \
                                 different body; replacing it is not an additive mapping change"
                            .into(),
                    });
                }
                None => merged.dynamic_templates.push(template.clone()),
            }
        }
        merged.validate()?;
        Ok(merged)
    }
}

fn conflict(field: &str, existing: &str, requested: &str) -> SearchError {
    SearchError::MappingConflict {
        field: field.to_string(),
        existing: existing.to_string(),
        requested: requested.to_string(),
    }
}

fn bool_text(value: bool) -> &'static str {
    if value { "true" } else { "false" }
}

fn value_text<T: Display>(value: &Option<T>) -> String {
    match value {
        Some(value) => value.to_string(),
        None => "<none>".to_string(),
    }
}

/// Refuse a declared change to a structural/analysis parameter.
fn refuse_option_change<T: PartialEq + Display>(
    path: &str,
    existing: &Option<T>,
    requested: &Option<T>,
) -> Result<(), SearchError> {
    if existing == requested || (existing.is_none() && requested.is_none()) {
        return Ok(());
    }
    Err(conflict(path, &value_text(existing), &value_text(requested)))
}

fn merge_mapper(
    existing: &mut FieldMapper,
    requested: &FieldMapper,
    path: &str,
) -> Result<(), SearchError> {
    if existing.field_type != requested.field_type {
        return Err(conflict(
            path,
            existing.field_type.as_str(),
            requested.field_type.as_str(),
        ));
    }
    if existing.future_parameters != requested.future_parameters {
        let text = |map: &BTreeMap<String, Value>| {
            serde_json::to_string(map).unwrap_or_else(|_| "<unprintable>".into())
        };
        return Err(conflict(
            path,
            &text(&existing.future_parameters),
            &text(&requested.future_parameters),
        ));
    }

    // Incompatible structural parameters: any declared change is refused.
    if existing.index != requested.index {
        return Err(conflict(
            path,
            bool_text(existing.index),
            bool_text(requested.index),
        ));
    }
    if existing.doc_values != requested.doc_values
        && (existing.doc_values.is_some() || requested.doc_values.is_some())
    {
        return Err(conflict(
            path,
            existing.doc_values.map(bool_text).unwrap_or("type default"),
            requested
                .doc_values
                .map(bool_text)
                .unwrap_or("type default"),
        ));
    }
    if existing.norms != requested.norms
        && (existing.norms.is_some() || requested.norms.is_some())
    {
        return Err(conflict(
            path,
            existing.norms.map(bool_text).unwrap_or("type default"),
            requested.norms.map(bool_text).unwrap_or("type default"),
        ));
    }
    if existing.store != requested.store {
        return Err(conflict(
            path,
            bool_text(existing.store),
            bool_text(requested.store),
        ));
    }
    if existing.format != requested.format {
        return Err(conflict(
            path,
            existing.format.as_deref().unwrap_or("<none>"),
            requested.format.as_deref().unwrap_or("<none>"),
        ));
    }
    if existing.analyzer != requested.analyzer
        && (existing.analyzer.is_some() || requested.analyzer.is_some())
    {
        return Err(conflict(
            path,
            existing.analyzer.as_deref().unwrap_or("<none>"),
            requested.analyzer.as_deref().unwrap_or("<none>"),
        ));
    }
    refuse_option_change(path, &existing.search_analyzer, &requested.search_analyzer)?;
    refuse_option_change(
        path,
        &existing.search_quote_analyzer,
        &requested.search_quote_analyzer,
    )?;
    refuse_option_change(path, &existing.normalizer, &requested.normalizer)?;
    refuse_option_change(path, &existing.index_options, &requested.index_options)?;
    refuse_option_change(path, &existing.term_vector, &requested.term_vector)?;
    refuse_option_change(path, &existing.similarity, &requested.similarity)?;
    refuse_option_change(
        path,
        &existing.position_increment_gap,
        &requested.position_increment_gap,
    )?;
    if existing.alias_path != requested.alias_path {
        return Err(conflict(
            path,
            existing.alias_path.as_deref().unwrap_or("<none>"),
            requested.alias_path.as_deref().unwrap_or("<none>"),
        ));
    }
    if existing.enabled != requested.enabled
        && (existing.enabled.is_some() || requested.enabled.is_some())
    {
        return Err(conflict(
            path,
            existing.enabled.map(bool_text).unwrap_or("<none>"),
            requested.enabled.map(bool_text).unwrap_or("<none>"),
        ));
    }
    refuse_option_change(
        path,
        &existing.eager_global_ordinals,
        &requested.eager_global_ordinals,
    )?;
    refuse_option_change(path, &existing.coerce, &requested.coerce)?;
    refuse_option_change(path, &existing.scaling_factor, &requested.scaling_factor)?;
    refuse_option_change(path, &existing.value, &requested.value)?;
    refuse_option_change(
        path,
        &existing.time_series_metric,
        &requested.time_series_metric,
    )?;
    if existing.time_series_dimension != requested.time_series_dimension {
        return Err(conflict(
            path,
            bool_text(existing.time_series_dimension),
            bool_text(requested.time_series_dimension),
        ));
    }

    // Additive parameters may be refined.
    if requested.ignore_above.is_some() {
        existing.ignore_above = requested.ignore_above;
    }
    if requested.ignore_malformed.is_some() {
        existing.ignore_malformed = requested.ignore_malformed;
    }
    if requested.null_value.is_some() {
        existing.null_value = requested.null_value.clone();
    }
    if requested.dynamic.is_some() {
        existing.dynamic = requested.dynamic;
    }
    for target in &requested.copy_to {
        if !existing.copy_to.contains(target) {
            existing.copy_to.push(target.clone());
        }
    }
    if let Some(meta) = &requested.meta {
        let mut combined = existing
            .meta
            .clone()
            .unwrap_or(Value::Object(Map::new()));
        merge_meta(&mut combined, meta);
        existing.meta = Some(combined);
    }

    merge_children(&mut existing.fields, &requested.fields, path)?;
    merge_children(&mut existing.properties, &requested.properties, path)?;
    Ok(())
}

fn merge_children(
    existing: &mut BTreeMap<String, FieldMapper>,
    requested: &BTreeMap<String, FieldMapper>,
    prefix: &str,
) -> Result<(), SearchError> {
    for (name, requested_child) in requested {
        let path = format!("{prefix}.{name}");
        match existing.get_mut(name) {
            Some(child) => merge_mapper(child, requested_child, &path)?,
            None => {
                existing.insert(name.clone(), requested_child.clone());
            }
        }
    }
    Ok(())
}

/// Recursively merge two `_meta` objects: keys in `update` win at the leaf
/// level, nested objects are merged key by key.
pub(crate) fn merge_meta(existing: &mut Value, update: &Value) {
    match (existing, update) {
        (Value::Object(existing), Value::Object(update)) => {
            for (key, value) in update {
                match existing.get_mut(key) {
                    Some(slot) => merge_meta(slot, value),
                    None => {
                        existing.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (slot, update) => *slot = update.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mapping(json: &str) -> IndexMapping {
        IndexMapping::from_json(&serde_json::from_str(json).unwrap()).unwrap()
    }

    /// T020: new fields, multi-fields and templates are accepted.
    #[test]
    fn additive_updates_are_accepted() {
        let existing = mapping(
            r#"{"properties": {
                "title": {"type": "text"},
                "author": {"type": "keyword"}
            }}"#,
        );
        let update = mapping(
            r#"{"properties": {
                "title": {"type": "text", "fields": {"raw": {"type": "keyword"}}},
                "tags": {"type": "keyword"},
                "meta": {"properties": {"lang": {"type": "keyword"}}}
            },
            "dynamic_templates": [
                {"strings": {"match_mapping_type": "string", "mapping": {"type": "keyword"}}}
            ]}"#,
        );
        let merged = existing.merged_with(&update).unwrap();
        // The original is untouched.
        assert!(existing.get("tags").is_none());
        assert!(existing.get("title.raw").is_none());

        assert!(merged.get("title.raw").is_some());
        assert!(merged.get("tags").is_some());
        assert_eq!(
            merged.get("meta.lang").unwrap().field_type,
            crate::mapping::FieldTypeId::Keyword
        );
        assert_eq!(merged.dynamic_templates().len(), 1);
        assert_eq!(merged.dynamic_templates()[0].name, "strings");

        // Adding the same template again is idempotent.
        let again = merged.merged_with(&update).unwrap();
        assert_eq!(again.dynamic_templates().len(), 1);
    }

    /// T074: every additive parameter refines an existing field.
    #[test]
    fn additive_parameters_are_refined() {
        let existing = mapping(
            r#"{"properties": {
                "body": {"type": "text", "copy_to": ["all"]},
                "all": {"type": "text"},
                "tag": {"type": "keyword"}
            }}"#,
        );
        let update = mapping(
            r#"{"properties": {
                "body": {"type": "text", "copy_to": ["all", "extra"], "meta": {"unit": "words"}},
                "all": {"type": "text"},
                "extra": {"type": "text"},
                "tag": {"type": "keyword", "ignore_above": 64, "null_value": "unknown",
                        "ignore_malformed": true, "meta": {"kind": "label"}}
            }}"#,
        );
        let merged = existing.merged_with(&update).unwrap();
        let body = merged.get("body").unwrap();
        assert_eq!(body.copy_to, vec!["all".to_string(), "extra".to_string()]);
        assert_eq!(body.meta, Some(serde_json::json!({"unit": "words"})));
        let tag = merged.get("tag").unwrap();
        assert_eq!(tag.ignore_above, Some(64));
        assert_eq!(tag.null_value, Some(Value::String("unknown".into())));
        assert_eq!(tag.ignore_malformed, Some(true));
        assert_eq!(tag.meta, Some(serde_json::json!({"kind": "label"})));
    }

    /// T020: a type change names the field and the required 010 transform.
    #[test]
    fn type_change_is_refused_naming_field_and_transform() {
        let existing = mapping(r#"{"properties": {"title": {"type": "text"}}}"#);
        let update = mapping(r#"{"properties": {"title": {"type": "keyword"}}}"#);
        let error = existing.merged_with(&update).unwrap_err();
        assert_eq!(
            error,
            SearchError::MappingConflict {
                field: "title".into(),
                existing: "text".into(),
                requested: "keyword".into(),
            }
        );
        let rendered = error.to_string();
        assert!(rendered.contains("title"));
        assert!(rendered.contains("010 transform"));
    }

    /// T020: an analyzer change is an incompatible mapping change.
    #[test]
    fn analyzer_change_is_refused_naming_field_and_transform() {
        let existing = mapping(
            r#"{"properties": {"body": {"type": "text", "analyzer": "standard"}}}"#,
        );
        let update =
            mapping(r#"{"properties": {"body": {"type": "text", "analyzer": "english"}}}"#);
        let error = existing.merged_with(&update).unwrap_err();
        assert_eq!(
            error,
            SearchError::MappingConflict {
                field: "body".into(),
                existing: "standard".into(),
                requested: "english".into(),
            }
        );
        assert!(error.to_string().contains("010 transform"));
    }

    /// T074: `search_analyzer`, `normalizer`, `index_options` and
    /// `position_increment_gap` changes are refused the same way.
    #[test]
    fn analysis_and_structure_changes_are_refused() {
        for (existing, update) in [
            (
                r#"{"properties": {"body": {"type": "text", "search_analyzer": "standard"}}}"#,
                r#"{"properties": {"body": {"type": "text", "search_analyzer": "english"}}}"#,
            ),
            (
                r#"{"properties": {"tag": {"type": "keyword", "normalizer": "lowercase"}}}"#,
                r#"{"properties": {"tag": {"type": "keyword", "normalizer": "asciifolding"}}}"#,
            ),
            (
                r#"{"properties": {"body": {"type": "text", "index_options": "positions"}}}"#,
                r#"{"properties": {"body": {"type": "text", "index_options": "offsets"}}}"#,
            ),
            (
                r#"{"properties": {"body": {"type": "text", "position_increment_gap": 100}}}"#,
                r#"{"properties": {"body": {"type": "text", "position_increment_gap": 7}}}"#,
            ),
        ] {
            let error = mapping(existing).merged_with(&mapping(update)).unwrap_err();
            assert!(matches!(error, SearchError::MappingConflict { .. }), "{error}");
            assert!(error.to_string().contains("010 transform"), "{error}");
        }
    }

    #[test]
    fn structural_flag_changes_are_refused() {
        let existing = mapping(r#"{"properties": {"tag": {"type": "keyword"}}}"#);
        for update in [
            r#"{"properties": {"tag": {"type": "keyword", "index": false}}}"#,
            r#"{"properties": {"tag": {"type": "keyword", "doc_values": false}}}"#,
            r#"{"properties": {"tag": {"type": "keyword", "store": true}}}"#,
        ] {
            let update = mapping(update);
            let error = existing.merged_with(&update).unwrap_err();
            assert!(
                matches!(error, SearchError::MappingConflict { ref field, .. } if field == "tag"),
                "{error}"
            );
        }

        // Additive refinements are accepted.
        let update =
            mapping(r#"{"properties": {"tag": {"type": "keyword", "ignore_above": 64}}}"#);
        let merged = existing.merged_with(&update).unwrap();
        assert_eq!(merged.get("tag").unwrap().ignore_above, Some(64));
    }

    /// T074: index `_meta` is merged key by key, never replaced.
    #[test]
    fn mapping_meta_is_merged_recursively() {
        let existing = mapping(
            r#"{"meta": {"owner": {"team": "sre"}, "version": 1},
                "properties": {"id": {"type": "keyword"}}}"#,
        );
        let update = mapping(
            r#"{"meta": {"owner": {"oncall": "search"}, "version": 2},
                "properties": {"id": {"type": "keyword"}}}"#,
        );
        let merged = existing.merged_with(&update).unwrap();
        let meta = merged.meta().expect("merged meta");
        assert_eq!(meta["owner"]["team"], "sre");
        assert_eq!(meta["owner"]["oncall"], "search");
        assert_eq!(meta["version"], 2);
    }

    #[test]
    fn conflicting_template_bodies_are_refused() {
        let existing = mapping(
            r#"{"dynamic_templates": [
                {"strings": {"match_mapping_type": "string", "mapping": {"type": "keyword"}}}
            ]}"#,
        );
        let update = mapping(
            r#"{"dynamic_templates": [
                {"strings": {"match_mapping_type": "string", "mapping": {"type": "text"}}}
            ]}"#,
        );
        let error = existing.merged_with(&update).unwrap_err();
        assert!(error.to_string().contains("strings"), "{error}");
        assert_eq!(error.code(), "mapper_parsing_exception");
    }
}
