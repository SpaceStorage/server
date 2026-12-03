//! `dynamic: true|false|strict` handling and mapper inference (`T021`,
//! `FR-OS-403`/`FR-OS-404`).
//!
//! Inference is deliberately the Increment-1 JSON value kinds only: boolean,
//! integer, floating point, string, object and arrays of those. A string is
//! mapped as `text` plus a `keyword` multi-field (`ignore_above: 256`), exactly
//! the ES dynamic default; date detection is **not** enabled in Increment 1 and
//! a caller that needs it declares a `date` field explicitly.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::error::SearchError;
use crate::mapping::IndexMapping;
use crate::mapping::FieldTypeId;
use crate::mapping::mapper::{FieldMapper, json_kind};

/// The ES `dynamic` setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DynamicMode {
    /// Infer and add an unmapped field.
    True,
    /// Ignore an unmapped field.
    False,
    /// Refuse an unmapped field by name.
    Strict,
}

impl DynamicMode {
    /// Parse a JSON boolean or the strings `true`/`false`/`strict`.
    pub fn parse(value: &Value) -> Result<Self, String> {
        match value {
            Value::Bool(true) => Ok(Self::True),
            Value::Bool(false) => Ok(Self::False),
            Value::String(text) if text == "true" => Ok(Self::True),
            Value::String(text) if text == "false" => Ok(Self::False),
            Value::String(text) if text == "strict" => Ok(Self::Strict),
            other => Err(format!(
                "dynamic must be true, false or strict, got {}",
                match other {
                    Value::String(text) => format!("string \"{text}\""),
                    other => json_kind(other).to_string(),
                }
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::True => "true",
            Self::False => "false",
            Self::Strict => "strict",
        }
    }
}

impl Default for DynamicMode {
    fn default() -> Self {
        Self::True
    }
}

/// Infer a mapper for one JSON value.
///
/// `None` means "no mapping is added" (JSON `null` and an empty array).
pub fn infer(field: &str, value: &Value) -> Result<Option<FieldMapper>, SearchError> {
    match value {
        Value::Null => Ok(None),
        Value::Bool(_) => Ok(Some(default_mapper(FieldTypeId::Boolean))),
        Value::Number(number) => {
            if number.is_i64() || number.is_u64() {
                if number.as_i64().is_none() && number.as_u64().is_none() {
                    return Err(SearchError::MappingParseError {
                        pointer: format!("/{}", field.replace('.', "/")),
                        detail: "integer is outside the long range".into(),
                    });
                }
                Ok(Some(default_mapper(FieldTypeId::Long)))
            } else {
                Ok(Some(default_mapper(FieldTypeId::Float)))
            }
        }
        Value::String(_) => Ok(Some(dynamic_string_mapper())),
        Value::Array(items) => infer_array(field, items),
        Value::Object(object) => Ok(Some(infer_object(field, object)?)),
    }
}

fn infer_array(field: &str, items: &[Value]) -> Result<Option<FieldMapper>, SearchError> {
    let mut inferred: Option<FieldMapper> = None;
    for item in items {
        let Some(mapper) = infer(field, item)? else {
            continue;
        };
        match &inferred {
            None => inferred = Some(mapper),
            Some(previous) if previous.field_type == mapper.field_type => {}
            Some(previous) => {
                return Err(SearchError::MappingParseError {
                    pointer: format!("/{}", field.replace('.', "/")),
                    detail: format!(
                        "array mixes {} and {} values; a dynamic field has one type",
                        previous.field_type, mapper.field_type
                    ),
                });
            }
        }
    }
    Ok(inferred)
}

/// Infer the `properties` of a dynamically-added object.
pub fn infer_object(
    field: &str,
    object: &Map<String, Value>,
) -> Result<FieldMapper, SearchError> {
    let mut properties = BTreeMap::new();
    for (name, value) in object {
        let child = if field.is_empty() {
            name.clone()
        } else {
            format!("{field}.{name}")
        };
        if let Some(mapper) = infer(&child, value)? {
            properties.insert(name.clone(), mapper);
        }
    }
    let mut mapper = default_mapper(FieldTypeId::Object);
    mapper.properties = properties;
    Ok(mapper)
}

fn default_mapper(field_type: FieldTypeId) -> FieldMapper {
    FieldMapper {
        field_type,
        declared_type: None,
        index: true,
        doc_values: None,
        store: false,
        norms: None,
        index_options: None,
        term_vector: None,
        similarity: None,
        eager_global_ordinals: None,
        ignore_above: None,
        ignore_malformed: None,
        null_value: None,
        coerce: None,
        scaling_factor: None,
        format: None,
        value: None,
        copy_to: Vec::new(),
        analyzer: None,
        search_analyzer: None,
        search_quote_analyzer: None,
        normalizer: None,
        position_increment_gap: None,
        time_series_dimension: false,
        time_series_metric: None,
        meta: None,
        dynamic: None,
        enabled: None,
        alias_path: None,
        properties: BTreeMap::new(),
        fields: BTreeMap::new(),
        vector: None,
        future_parameters: BTreeMap::new(),
    }
}

fn dynamic_string_mapper() -> FieldMapper {
    let mut mapper = default_mapper(FieldTypeId::Text);
    let mut keyword = default_mapper(FieldTypeId::Keyword);
    keyword.ignore_above = Some(256);
    mapper.fields.insert("keyword".into(), keyword);
    mapper
}

/// Apply a dynamic-mapping pass to `index` for one document.
///
/// Returns `true` when the mapping grew. `strict` refuses an unmapped field by
/// name; `false` skips it; `true` infers and inserts it. Inner objects inherit
/// the parent's setting unless they declare their own.
pub fn apply(index: &mut IndexMapping, document: &Value) -> Result<bool, SearchError> {
    let object = document
        .as_object()
        .ok_or_else(|| SearchError::MappingParseError {
            pointer: "/_source".into(),
            detail: "a document must be a JSON object".into(),
        })?;
    let mode = index.dynamic();
    apply_object(index.properties_mut(), mode, object, "")
}

fn apply_object(
    properties: &mut BTreeMap<String, FieldMapper>,
    mode: DynamicMode,
    object: &Map<String, Value>,
    prefix: &str,
) -> Result<bool, SearchError> {
    let mut changed = false;
    for (name, value) in object {
        let path = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}.{name}")
        };
        if let Some(mapper) = properties.get_mut(name) {
            if mapper.field_type.is_object_like() {
                let child_mode = mapper.dynamic.unwrap_or(mode);
                changed |= apply_nested(
                    &mut mapper.properties,
                    child_mode,
                    value,
                    &path,
                )?;
            }
            continue;
        }
        match mode {
            DynamicMode::Strict => {
                return Err(SearchError::StrictDynamicMapping { field: path });
            }
            DynamicMode::False => {}
            DynamicMode::True => {
                if let Some(mut mapper) = infer(&path, value)? {
                    if mapper.field_type.is_object_like() {
                        let child_mode = mapper.dynamic.unwrap_or(mode);
                        // The nested pass grows the *child* mapping; the inserted
                        // mapper already carries those properties.
                        let _ = apply_nested(
                            &mut mapper.properties,
                            child_mode,
                            value,
                            &path,
                        )?;
                    }
                    properties.insert(name.clone(), mapper);
                    changed = true;
                }
            }
        }
    }
    Ok(changed)
}

/// Recurse into an object or an array of objects.
fn apply_nested(
    properties: &mut BTreeMap<String, FieldMapper>,
    mode: DynamicMode,
    value: &Value,
    path: &str,
) -> Result<bool, SearchError> {
    match value {
        Value::Object(object) => apply_object(properties, mode, object, path),
        Value::Array(items) => {
            let mut changed = false;
            for item in items {
                if let Value::Object(object) = item {
                    changed |= apply_object(properties, mode, object, path)?;
                }
            }
            Ok(changed)
        }
        _ => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mapping::IndexMapping;

    fn mapping(json: &str) -> IndexMapping {
        IndexMapping::from_json(&serde_json::from_str(json).unwrap()).unwrap()
    }

    fn doc(json: &str) -> Value {
        serde_json::from_str(json).unwrap()
    }

    /// T021: inference for every Inc-1 JSON value kind.
    #[test]
    fn inference_covers_the_inc1_value_kinds() {
        assert_eq!(
            infer("f", &Value::Bool(true)).unwrap().unwrap().field_type,
            FieldTypeId::Boolean
        );
        assert_eq!(
            infer("f", &Value::from(42)).unwrap().unwrap().field_type,
            FieldTypeId::Long
        );
        assert_eq!(
            infer("f", &Value::from(4.5)).unwrap().unwrap().field_type,
            FieldTypeId::Float
        );
        assert_eq!(
            infer("f", &Value::from("text")).unwrap().unwrap().field_type,
            FieldTypeId::Text
        );
        assert_eq!(
            infer("f", &doc(r#"{"a": 1}"#)).unwrap().unwrap().field_type,
            FieldTypeId::Object
        );
        assert_eq!(
            infer("f", &doc("[1, 2, 3]")).unwrap().unwrap().field_type,
            FieldTypeId::Long
        );
        assert!(infer("f", &Value::Null).unwrap().is_none());
        assert!(infer("f", &doc("[]")).unwrap().is_none());

        let text = infer("f", &Value::from("text")).unwrap().unwrap();
        assert_eq!(text.fields["keyword"].field_type, FieldTypeId::Keyword);
        assert_eq!(text.fields["keyword"].ignore_above, Some(256));

        let mixed = infer("f", &doc(r#"[1, "two"]"#)).unwrap_err();
        assert!(mixed.to_string().contains("mixes long and text"), "{mixed}");
    }

    /// T021: `true` grows the mapping, `false` ignores, `strict` refuses.
    #[test]
    fn modes_grow_ignore_and_refuse() {
        let mut index = mapping(r#"{"properties": {"known": {"type": "keyword"}}}"#);
        assert!(apply(&mut index, &doc(r#"{"known": "a", "extra": 1}"#)).unwrap());
        assert_eq!(
            index.properties()["extra"].field_type,
            FieldTypeId::Long
        );

        let mut relaxed = mapping(r#"{"dynamic": false, "properties": {}}"#);
        assert!(!apply(&mut relaxed, &doc(r#"{"extra": 1}"#)).unwrap());
        assert!(relaxed.properties().is_empty());

        let mut strict = mapping(r#"{"dynamic": "strict", "properties": {}}"#);
        let error = apply(&mut strict, &doc(r#"{"extra": 1}"#)).unwrap_err();
        assert_eq!(
            error,
            SearchError::StrictDynamicMapping {
                field: "extra".into()
            }
        );
        assert!(strict.properties().is_empty(), "no partial mutation");

        // A nested object declares its own mode and wins over the parent.
        let mut index = mapping(
            r#"{"dynamic": "strict",
                "properties": {"inner": {"type": "object", "dynamic": true,
                                          "properties": {}}}}"#,
        );
        assert!(
            apply(&mut index, &doc(r#"{"inner": {"fresh": "x"}}"#)).unwrap(),
            "the object's own dynamic:true applies"
        );
        assert!(index.get("inner.fresh").is_some());
    }

    #[test]
    fn inferred_objects_nest_their_properties() {
        let mut index = IndexMapping::empty();
        assert!(apply(&mut index, &doc(r#"{"author": {"name": "Ada", "age": 36}}"#)).unwrap());
        assert_eq!(
            index.get("author.name").unwrap().field_type,
            FieldTypeId::Text
        );
        assert_eq!(
            index.get("author.age").unwrap().field_type,
            FieldTypeId::Long
        );
    }
}
