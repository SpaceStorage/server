//! The index mapping aggregate (`T023`, `FR-OS-401`/`FR-OS-416`).
//!
//! [`IndexMapping`] is the whole mapped shape of one index: the index-level
//! `dynamic` setting, the property tree and the ordered dynamic templates. It
//! round-trips through JSON: `decode(encode(x)) == x`, which the golden fixtures
//! under `crates/search/tests/fixtures/mapping/` pin.

pub mod datatype;
pub mod dynamic;
pub mod mapper;
pub mod merge;
pub mod object;
pub mod parameters;
pub mod validate;

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::error::SearchError;
use crate::mapping::dynamic::DynamicMode;
use crate::mapping::mapper::json_kind;

pub use datatype::{
    Availability, FIELD_TYPES, FieldDatatype, FieldType, FieldTypeId, FieldTypeRegistry,
};
pub use mapper::{FIELD_PARAMETERS, FieldMapper as Mapper};
pub use mapper::FieldMapper;

/// One dynamic template: a name and its (validated) body.
///
/// Templates keep declaration order; an update may add a name but never replace
/// a body (`T020`).
#[derive(Debug, Clone, PartialEq)]
pub struct DynamicTemplate {
    pub name: String,
    pub body: Value,
}

/// The mapped shape of one index.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct IndexMapping {
    dynamic: Option<DynamicMode>,
    properties: BTreeMap<String, FieldMapper>,
    dynamic_templates: Vec<DynamicTemplate>,
    /// Free-form index mapping metadata; merged, never replaced (`T074`).
    meta: Option<Value>,
}

impl IndexMapping {
    /// An empty mapping (`dynamic` defaults to `true`, no fields).
    pub fn empty() -> Self {
        Self::default()
    }

    /// Parse a mapping body.
    ///
    /// Accepts the mapping object itself or a create-index payload with a
    /// `mappings` member. Unknown mapping-level keys are refused with a JSON
    /// pointer rather than ignored (`FR-OS-414`).
    pub fn from_json(value: &Value) -> Result<Self, SearchError> {
        let body = value.as_object().ok_or_else(|| SearchError::MappingParseError {
            pointer: "/".into(),
            detail: "a mapping must be a JSON object".into(),
        })?;
        let body = match body.get("mappings") {
            Some(Value::Object(inner)) => inner,
            Some(other) => {
                return Err(SearchError::MappingParseError {
                    pointer: "/mappings".into(),
                    detail: format!("mappings must be an object, got {}", json_kind(other)),
                });
            }
            None => body,
        };

        let mut mapping = Self::empty();
        for (key, value) in body {
            match key.as_str() {
                "dynamic" => {
                    let mode = DynamicMode::parse(value).map_err(|detail| {
                        SearchError::MappingParseError {
                            pointer: "/dynamic".into(),
                            detail,
                        }
                    })?;
                    mapping.dynamic = Some(mode);
                }
                "properties" => {
                    let properties =
                        value.as_object().ok_or_else(|| SearchError::MappingParseError {
                            pointer: "/properties".into(),
                            detail: format!(
                                "properties must be an object, got {}",
                                json_kind(value)
                            ),
                        })?;
                    for (name, field) in properties {
                        let field_body = field.as_object().ok_or_else(|| {
                            SearchError::MappingParseError {
                                pointer: format!("/properties/{name}"),
                                detail: "a field mapping must be an object".into(),
                            }
                        })?;
                        mapping.properties.insert(
                            name.clone(),
                            FieldMapper::parse(name, field_body)?,
                        );
                    }
                }
                "dynamic_templates" => {
                    let templates =
                        value.as_array().ok_or_else(|| SearchError::MappingParseError {
                            pointer: "/dynamic_templates".into(),
                            detail: format!(
                                "dynamic_templates must be an array, got {}",
                                json_kind(value)
                            ),
                        })?;
                    for (index, template) in templates.iter().enumerate() {
                        let pointer = format!("/dynamic_templates/{index}");
                        let object = template.as_object().ok_or_else(|| {
                            SearchError::MappingParseError {
                                pointer: pointer.clone(),
                                detail: "a dynamic template must be an object".into(),
                            }
                        })?;
                        if object.len() != 1 {
                            return Err(SearchError::MappingParseError {
                                pointer: pointer.clone(),
                                detail: "a dynamic template must have exactly one name key".into(),
                            });
                        }
                        let (name, template_body) = object.iter().next().expect("one entry");
                        if !template_body.is_object() {
                            return Err(SearchError::MappingParseError {
                                pointer: format!("{pointer}/{name}"),
                                detail: "a dynamic template body must be an object".into(),
                            });
                        }
                        if mapping
                            .dynamic_templates
                            .iter()
                            .any(|existing| &existing.name == name)
                        {
                            return Err(SearchError::MappingParseError {
                                pointer: format!("{pointer}/{name}"),
                                detail: "duplicate dynamic template name".into(),
                            });
                        }
                        mapping.dynamic_templates.push(DynamicTemplate {
                            name: name.clone(),
                            body: template_body.clone(),
                        });
                    }
                }
                "meta" => {
                    match value {
                        Value::Null => mapping.meta = None,
                        Value::Object(_) => mapping.meta = Some(value.clone()),
                        other => {
                            return Err(SearchError::MappingParseError {
                                pointer: "/meta".into(),
                                detail: format!("meta must be an object, got {}", json_kind(other)),
                            })
                        }
                    }
                }
                other => {
                    return Err(SearchError::MappingParseError {
                        pointer: format!("/{other}"),
                        detail: "unknown mapping-level setting".into(),
                    });
                }
            }
        }
        // Alias/graph validation is a separate step (`IndexMapping::validate`),
        // so a mapping can be parsed before its full graph is known.
        Ok(mapping)
    }

    /// Serialize the mapping back to its body.
    pub fn to_json(&self) -> Value {
        let mut body = Map::new();
        if let Some(dynamic) = self.dynamic {
            body.insert(
                "dynamic".into(),
                Value::String(dynamic.as_str().into()),
            );
        }
        if !self.properties.is_empty() {
            body.insert(
                "properties".into(),
                Value::Object(
                    self.properties
                        .iter()
                        .map(|(name, mapper)| (name.clone(), mapper.to_json()))
                        .collect(),
                ),
            );
        }
        if !self.dynamic_templates.is_empty() {
            let templates = self
                .dynamic_templates
                .iter()
                .map(|template| {
                    let mut one = Map::new();
                    one.insert(template.name.clone(), template.body.clone());
                    Value::Object(one)
                })
                .collect();
            body.insert("dynamic_templates".into(), Value::Array(templates));
        }
        if let Some(meta) = &self.meta {
            body.insert("meta".into(), meta.clone());
        }
        Value::Object(body)
    }

    /// The index mapping `_meta`, when the mapping carried one.
    pub fn meta(&self) -> Option<&Value> {
        self.meta.as_ref()
    }

    /// Replace the mapping `_meta` (the merge path uses this after a recursive
    /// merge of the update's keys).
    pub(crate) fn set_meta(&mut self, meta: Option<Value>) {
        self.meta = meta;
    }

    /// The effective `dynamic` setting (`true` when the mapping did not override
    /// it).
    pub fn dynamic(&self) -> DynamicMode {
        self.dynamic.unwrap_or_default()
    }

    /// The declared override, if the mapping body carried one.
    pub fn dynamic_override(&self) -> Option<DynamicMode> {
        self.dynamic
    }

    /// Set the index-level `dynamic` setting.
    pub fn set_dynamic(&mut self, mode: DynamicMode) {
        self.dynamic = Some(mode);
    }

    /// The property tree.
    pub fn properties(&self) -> &BTreeMap<String, FieldMapper> {
        &self.properties
    }

    /// Mutable property tree (the dynamic-mapping pass uses this).
    pub fn properties_mut(&mut self) -> &mut BTreeMap<String, FieldMapper> {
        &mut self.properties
    }

    /// The dynamic templates in declaration order.
    pub fn dynamic_templates(&self) -> &[DynamicTemplate] {
        &self.dynamic_templates
    }

    /// Number of top-level fields (not counting children or multi-fields).
    pub fn len(&self) -> usize {
        self.properties.len()
    }

    pub fn is_empty(&self) -> bool {
        self.properties.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every fixture under `tests/fixtures/mapping/` round-trips through JSON.
    const FIXTURES: &[(&str, &str)] = &[
        (
            "text_keyword.json",
            include_str!("../../tests/fixtures/mapping/text_keyword.json"),
        ),
        (
            "numerics.json",
            include_str!("../../tests/fixtures/mapping/numerics.json"),
        ),
        (
            "objects.json",
            include_str!("../../tests/fixtures/mapping/objects.json"),
        ),
        (
            "aliases.json",
            include_str!("../../tests/fixtures/mapping/aliases.json"),
        ),
        (
            "dynamic_templates.json",
            include_str!("../../tests/fixtures/mapping/dynamic_templates.json"),
        ),
    ];

    /// T023: `decode(encode(x)) == x` for every fixture mapping, and the encoded
    /// form is stable under a second round trip.
    #[test]
    fn fixture_mappings_round_trip() {
        for (name, text) in FIXTURES {
            let value: Value = serde_json::from_str(text).expect("fixture json");
            let decoded = IndexMapping::from_json(&value)
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            let encoded = decoded.to_json();
            let decoded_again = IndexMapping::from_json(&encoded)
                .unwrap_or_else(|e| panic!("{name} re-decode: {e}"));
            assert_eq!(decoded_again, decoded, "{name}: decode(encode(x)) != x");
            assert_eq!(
                decoded_again.to_json(),
                encoded,
                "{name}: encode is not stable"
            );
            assert!(!decoded.is_empty(), "{name}: fixture is not empty");
            decoded.validate().unwrap_or_else(|e| panic!("{name}: {e}"));
        }
    }

    #[test]
    fn mapping_level_settings_parse_and_reflect() {
        let mapping = IndexMapping::from_json(&serde_json::json!({
            "dynamic": false,
            "properties": {"id": {"type": "keyword"}}
        }))
        .unwrap();
        assert_eq!(mapping.dynamic(), DynamicMode::False);
        assert_eq!(mapping.dynamic_override(), Some(DynamicMode::False));
        assert_eq!(mapping.len(), 1);
        assert!(!mapping.is_empty());

        // The create-index wrapper shape is accepted too.
        let wrapped = IndexMapping::from_json(&serde_json::json!({
            "mappings": {"properties": {"id": {"type": "keyword"}}}
        }))
        .unwrap();
        assert_eq!(wrapped.get("id").unwrap().field_type, FieldTypeId::Keyword);

        // Detection is disabled in Increment 1: a plain string stays text.
        let dynamic = IndexMapping::from_json(&serde_json::json!({
            "properties": {"when": {"type": "text"}}
        }))
        .unwrap();
        assert!(dynamic.dynamic_templates().is_empty());
        assert_eq!(dynamic.dynamic(), DynamicMode::True);
    }

    #[test]
    fn unknown_mapping_level_setting_is_refused_with_a_pointer() {
        let error = IndexMapping::from_json(&serde_json::json!({
            "propeties": {"id": {"type": "keyword"}}
        }))
        .unwrap_err();
        assert!(matches!(
            error,
            SearchError::MappingParseError { ref pointer, .. } if pointer == "/propeties"
        ));
    }
}
