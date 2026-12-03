//! Field mappers and the full Increment-2 parameter set (`T073`,
//! `FR-OS-402`/`FR-OS-414`).
//!
//! A [`FieldMapper`] is the parsed, validated form of one mapping body. Every
//! parameter the mapper accepts is listed in [`crate::mapping::parameters::FIELD_PARAMETERS`];
//! anything else is refused as [`SearchError::UnknownFieldParam`] naming the field
//! and the parameter, and an unregistered type is refused as
//! [`SearchError::UnknownFieldType`]. No parameter is silently dropped: every
//! accepted name is stored on the mapper and round-trips through `to_json`.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::error::SearchError;
use crate::mapping::datatype::{FieldTypeId, FieldTypeRegistry};
use crate::mapping::dynamic::DynamicMode;
use crate::mapping::parameters::{
    self, optional_bool, optional_enum, optional_positive_f64, optional_scalar,
    optional_string, optional_u32, string_list_param, TERM_VECTOR_VALUES, TIME_SERIES_METRICS,
    LATER_TYPE_PARAMETERS,
};

pub(crate) use crate::mapping::parameters::json_kind;

/// Every parameter the mapper implements, re-exported for existing callers.
pub use crate::mapping::parameters::FIELD_PARAMETERS;

/// One parsed field mapper.
#[derive(Debug, Clone, PartialEq)]
pub struct FieldMapper {
    /// The resolved registry type.
    pub field_type: FieldTypeId,
    /// The spelling the client used when it differs from the canonical name
    /// (`dense_vector` for `knn_vector`, `flattened` for `flat_object`).
    pub declared_type: Option<String>,
    /// `index` (default `true`); structure types do not accept it.
    pub index: bool,
    /// `doc_values`, or `None` to inherit the type's capability.
    pub doc_values: Option<bool>,
    /// `store` (default `false`).
    pub store: bool,
    /// `norms`, or `None` to inherit the type's capability.
    pub norms: Option<bool>,
    /// `index_options`, validated against the type row.
    pub index_options: Option<String>,
    /// `term_vector`.
    pub term_vector: Option<String>,
    /// `similarity`.
    pub similarity: Option<String>,
    /// `eager_global_ordinals`.
    pub eager_global_ordinals: Option<bool>,
    /// `ignore_above` in UTF-8 code points.
    pub ignore_above: Option<u32>,
    /// `ignore_malformed`.
    pub ignore_malformed: Option<bool>,
    /// `null_value` (a scalar; JSON objects/arrays are refused).
    pub null_value: Option<Value>,
    /// `coerce`.
    pub coerce: Option<bool>,
    /// `scaling_factor` (declared for `scaled_float`).
    pub scaling_factor: Option<f64>,
    /// `format` for `date`.
    pub format: Option<String>,
    /// `value` for `constant_keyword`.
    pub value: Option<Value>,
    /// `copy_to` target paths.
    pub copy_to: Vec<String>,
    /// `analyzer` (index-time).
    pub analyzer: Option<String>,
    /// `search_analyzer`.
    pub search_analyzer: Option<String>,
    /// `search_quote_analyzer`.
    pub search_quote_analyzer: Option<String>,
    /// `normalizer` for keyword-like fields.
    pub normalizer: Option<String>,
    /// `position_increment_gap` between values of one document.
    pub position_increment_gap: Option<u32>,
    /// `time_series_dimension` (declared; create-index refuses the series).
    pub time_series_dimension: bool,
    /// `time_series_metric` (declared; create-index refuses the series).
    pub time_series_metric: Option<String>,
    /// Free-form `meta`.
    pub meta: Option<Value>,
    /// `dynamic` on an `object`/`nested` field.
    pub dynamic: Option<DynamicMode>,
    /// `enabled` on an `object`/`nested` field.
    pub enabled: Option<bool>,
    /// `path` for an `alias` field.
    pub alias_path: Option<String>,
    /// Child fields of an `object`/`nested` field, keyed by simple name.
    pub properties: BTreeMap<String, FieldMapper>,
    /// Multi-fields, keyed by simple name.
    pub fields: BTreeMap<String, FieldMapper>,
    /// The parsed `knn_vector`/`dense_vector` declaration, `None` for every
    /// other datatype (`T129`).
    pub vector: Option<crate::vector::field::VectorFieldSpec>,
    /// Parameters of a declared-but-later datatype (`dims`, `relations`, …).
    /// Only populated for a row whose [`crate::mapping::Availability`] is not
    /// ready; create-index refuses that field before it can index a document.
    pub future_parameters: BTreeMap<String, Value>,
}

impl FieldMapper {
    /// The spelling to report in an error: the client's alias when it used one.
    pub fn declared_name(&self) -> &str {
        self.declared_type
            .as_deref()
            .unwrap_or_else(|| self.field_type.as_str())
    }

    /// Effective `doc_values`: the declared value, else the type default.
    pub fn doc_values(&self) -> bool {
        self.doc_values
            .unwrap_or_else(|| self.field_type.capabilities().doc_values)
    }

    /// Effective `norms`: the declared value, else the type default.
    pub fn norms(&self) -> bool {
        self.norms
            .unwrap_or_else(|| self.field_type.capabilities().norms)
    }

    /// Parse one mapping body. `field` is the path used in errors.
    ///
    /// A body without `type` is an `object` when it declares `properties`, and a
    /// parse error otherwise: the mapper does not guess a scalar type.
    pub fn parse(field: &str, body: &Map<String, Value>) -> Result<Self, SearchError> {
        let pointer = format!("/properties/{}", field.replace('.', "/properties/"));

        let declared = match body.get("type") {
            Some(Value::String(name)) => Some(name.clone()),
            Some(other) => {
                return Err(SearchError::MappingParseError {
                    pointer: format!("{pointer}/type"),
                    detail: format!("type must be a string, got {}", json_kind(other)),
                });
            }
            None => None,
        };

        let field_type = match declared.as_deref() {
            Some(name) => FieldTypeRegistry::new().resolve(field, name)?.id,
            None if body.contains_key("properties") => FieldTypeId::Object,
            None => {
                return Err(SearchError::MappingParseError {
                    pointer: format!("{pointer}/type"),
                    detail: "field declares neither `type` nor `properties`".into(),
                });
            }
        };
        let declared_type = declared.filter(|name| name != field_type.as_str());

        if field_type.is_object_like() || field_type == FieldTypeId::Alias {
            if body.contains_key("index") {
                return Err(SearchError::MappingParseError {
                    pointer: format!("{pointer}/index"),
                    detail: format!("`index` is not a valid parameter on a {field_type} field"),
                });
            }
        }

        // An unknown *type* is named before its parameters, so a documented
        // vector type is refused as `dense_vector` rather than as `dims`.
        parameters::ensure_known_for_field(field, field_type, body)?;
        let mut future_parameters = BTreeMap::new();
        if !field_type.is_ready() {
            for key in body.keys() {
                if LATER_TYPE_PARAMETERS.contains(&key.as_str()) {
                    future_parameters.insert(key.clone(), body[key].clone());
                }
            }
            if let Some(dims) = body.get("dims") {
                if !dims.as_u64().is_some_and(|value| value > 0) {
                    return Err(SearchError::MappingParseError {
                        pointer: format!("{pointer}/dims"),
                        detail: "`dims` must be a positive integer".into(),
                    });
                }
            }
        }

        let index = optional_bool(body, &pointer, "index")?.unwrap_or(true);
        let doc_values = optional_bool(body, &pointer, "doc_values")?;
        let store = optional_bool(body, &pointer, "store")?.unwrap_or(false);
        let norms = optional_bool(body, &pointer, "norms")?;
        let eager_global_ordinals = optional_bool(body, &pointer, "eager_global_ordinals")?;
        let ignore_malformed = optional_bool(body, &pointer, "ignore_malformed")?;
        let coerce = optional_bool(body, &pointer, "coerce")?;
        let dynamic = match body.get("dynamic") {
            Some(value) => Some(DynamicMode::parse(value).map_err(|detail| {
                SearchError::MappingParseError {
                    pointer: format!("{pointer}/dynamic"),
                    detail,
                }
            })?),
            None => None,
        };

        let index_options = match optional_string(body, &pointer, "index_options")? {
            Some(value) => {
                parameters::validate_index_options(
                    field,
                    &pointer,
                    &value,
                    field_type.capabilities(),
                )?;
                Some(value)
            }
            None => None,
        };
        let term_vector = optional_enum(body, &pointer, "term_vector", TERM_VECTOR_VALUES)?;
        let similarity = optional_string(body, &pointer, "similarity")?;
        let ignore_above = optional_u32(body, &pointer, "ignore_above")?;
        let null_value = optional_scalar(body, &pointer, "null_value")?;
        let scaling_factor = optional_positive_f64(body, &pointer, "scaling_factor")?;
        let value = optional_scalar(body, &pointer, "value")?;
        let copy_to = string_list_param(body, &pointer, "copy_to")?;
        let position_increment_gap = optional_u32(body, &pointer, "position_increment_gap")?;
        let time_series_dimension =
            optional_bool(body, &pointer, "time_series_dimension")?.unwrap_or(false);
        let time_series_metric =
            optional_enum(body, &pointer, "time_series_metric", TIME_SERIES_METRICS)?;

        let format = optional_string(body, &pointer, "format")?;
        if format.is_some()
            && !matches!(field_type, FieldTypeId::Date | FieldTypeId::DateNanos)
        {
            return Err(SearchError::MappingParseError {
                pointer: format!("{pointer}/format"),
                detail: format!("`format` is only valid on a date field, not {field_type}"),
            });
        }

        let analyzer = optional_string(body, &pointer, "analyzer")?;
        let search_analyzer = optional_string(body, &pointer, "search_analyzer")?;
        let search_quote_analyzer = optional_string(body, &pointer, "search_quote_analyzer")?;
        let normalizer = optional_string(body, &pointer, "normalizer")?;

        let enabled = optional_bool(body, &pointer, "enabled")?;
        if enabled.is_some() && !field_type.is_object_like() {
            return Err(SearchError::MappingParseError {
                pointer: format!("{pointer}/enabled"),
                detail: format!("`enabled` is only valid on an object/nested field, not {field_type}"),
            });
        }

        // A served `knn_vector` field parses its own parameter block; the
        // declaration is what the document side and the projection both read.
        let vector = if field_type == FieldTypeId::KnnVector {
            Some(crate::vector::field::VectorFieldSpec::from_mapping(
                field,
                &pointer,
                body,
            )?)
        } else {
            None
        };

        let meta = match body.get("meta") {
            None | Some(Value::Null) => None,
            Some(value @ Value::Object(_)) => Some(value.clone()),
            Some(other) => {
                return Err(SearchError::MappingParseError {
                    pointer: format!("{pointer}/meta"),
                    detail: format!("meta must be an object, got {}", json_kind(other)),
                });
            }
        };

        let alias_path = match (field_type, body.get("path")) {
            (FieldTypeId::Alias, Some(Value::String(path))) if !path.is_empty() => {
                Some(path.clone())
            }
            (FieldTypeId::Alias, Some(_)) => {
                return Err(SearchError::MappingParseError {
                    pointer: format!("{pointer}/path"),
                    detail: "an alias requires a non-empty `path`".into(),
                });
            }
            (FieldTypeId::Alias, None) => {
                return Err(SearchError::MappingParseError {
                    pointer: format!("{pointer}/path"),
                    detail: "an alias requires a `path`".into(),
                });
            }
            (_, Some(_)) => {
                return Err(SearchError::MappingParseError {
                    pointer: format!("{pointer}/path"),
                    detail: "`path` is only valid on an alias field".into(),
                });
            }
            (_, None) => None,
        };

        if field_type == FieldTypeId::Alias && body.contains_key("fields") {
            return Err(SearchError::MappingParseError {
                pointer: format!("{pointer}/fields"),
                detail: "an alias cannot declare multi-fields".into(),
            });
        }

        let properties = parse_children(
            field,
            &format!("{pointer}/properties"),
            body.get("properties"),
        )?;
        let fields = parse_children(field, &format!("{pointer}/fields"), body.get("fields"))?;
        if !properties.is_empty() && !field_type.is_object_like() {
            return Err(SearchError::MappingParseError {
                pointer: format!("{pointer}/properties"),
                detail: format!("`properties` is only valid on object/nested, not {field_type}"),
            });
        }
        if !fields.is_empty() && field_type.is_object_like() {
            return Err(SearchError::MappingParseError {
                pointer: format!("{pointer}/fields"),
                detail: "an object/nested field uses `properties`, not `fields`".into(),
            });
        }

        Ok(Self {
            field_type,
            declared_type,
            index,
            doc_values,
            store,
            norms,
            index_options,
            term_vector,
            similarity,
            eager_global_ordinals,
            ignore_above,
            ignore_malformed,
            null_value,
            coerce,
            scaling_factor,
            format,
            value,
            copy_to,
            analyzer,
            search_analyzer,
            search_quote_analyzer,
            normalizer,
            position_increment_gap,
            time_series_dimension,
            time_series_metric,
            meta,
            dynamic,
            enabled,
            alias_path,
            properties,
            fields,
            vector,
            future_parameters,
        })
    }

    /// Serialize one mapper back to its mapping body (the inverse of
    /// [`Self::parse`]).
    pub fn to_json(&self) -> Value {
        let mut body = Map::new();
        body.insert(
            "type".into(),
            Value::String(self.declared_name().into()),
        );
        if !self.field_type.is_object_like() && self.field_type != FieldTypeId::Alias {
            if !self.index {
                body.insert("index".into(), Value::Bool(false));
            }
        }
        if let Some(doc_values) = self.doc_values {
            body.insert("doc_values".into(), Value::Bool(doc_values));
        }
        if self.store {
            body.insert("store".into(), Value::Bool(true));
        }
        if let Some(norms) = self.norms {
            body.insert("norms".into(), Value::Bool(norms));
        }
        if let Some(index_options) = &self.index_options {
            body.insert("index_options".into(), Value::String(index_options.clone()));
        }
        if let Some(term_vector) = &self.term_vector {
            body.insert("term_vector".into(), Value::String(term_vector.clone()));
        }
        if let Some(similarity) = &self.similarity {
            body.insert("similarity".into(), Value::String(similarity.clone()));
        }
        if let Some(eager) = self.eager_global_ordinals {
            body.insert("eager_global_ordinals".into(), Value::Bool(eager));
        }
        if let Some(ignore_above) = self.ignore_above {
            body.insert("ignore_above".into(), Value::from(ignore_above));
        }
        if let Some(ignore_malformed) = self.ignore_malformed {
            body.insert("ignore_malformed".into(), Value::Bool(ignore_malformed));
        }
        if let Some(null_value) = &self.null_value {
            body.insert("null_value".into(), null_value.clone());
        }
        if let Some(coerce) = self.coerce {
            body.insert("coerce".into(), Value::Bool(coerce));
        }
        if let Some(scaling_factor) = self.scaling_factor {
            body.insert("scaling_factor".into(), Value::from(scaling_factor));
        }
        if let Some(format) = &self.format {
            body.insert("format".into(), Value::String(format.clone()));
        }
        if let Some(value) = &self.value {
            body.insert("value".into(), value.clone());
        }
        if !self.copy_to.is_empty() {
            body.insert(
                "copy_to".into(),
                Value::Array(
                    self.copy_to
                        .iter()
                        .map(|path| Value::String(path.clone()))
                        .collect(),
                ),
            );
        }
        if let Some(analyzer) = &self.analyzer {
            body.insert("analyzer".into(), Value::String(analyzer.clone()));
        }
        if let Some(analyzer) = &self.search_analyzer {
            body.insert("search_analyzer".into(), Value::String(analyzer.clone()));
        }
        if let Some(analyzer) = &self.search_quote_analyzer {
            body.insert(
                "search_quote_analyzer".into(),
                Value::String(analyzer.clone()),
            );
        }
        if let Some(normalizer) = &self.normalizer {
            body.insert("normalizer".into(), Value::String(normalizer.clone()));
        }
        if let Some(gap) = self.position_increment_gap {
            body.insert("position_increment_gap".into(), Value::from(gap));
        }
        if self.time_series_dimension {
            body.insert("time_series_dimension".into(), Value::Bool(true));
        }
        if let Some(metric) = &self.time_series_metric {
            body.insert("time_series_metric".into(), Value::String(metric.clone()));
        }
        if let Some(meta) = &self.meta {
            body.insert("meta".into(), meta.clone());
        }
        if let Some(dynamic) = self.dynamic {
            body.insert("dynamic".into(), Value::String(dynamic.as_str().into()));
        }
        if let Some(enabled) = self.enabled {
            body.insert("enabled".into(), Value::Bool(enabled));
        }
        if let Some(path) = &self.alias_path {
            body.insert("path".into(), Value::String(path.clone()));
        }
        if !self.properties.is_empty() {
            body.insert(
                "properties".into(),
                Value::Object(children_to_json(&self.properties)),
            );
        }
        if !self.fields.is_empty() {
            body.insert("fields".into(), Value::Object(children_to_json(&self.fields)));
        }
        if let Some(vector) = &self.vector {
            vector.write_json(&mut body);
        }
        for (name, value) in &self.future_parameters {
            body.insert(name.clone(), value.clone());
        }
        Value::Object(body)
    }
}

fn parse_children(
    field: &str,
    pointer: &str,
    value: Option<&Value>,
) -> Result<BTreeMap<String, FieldMapper>, SearchError> {
    let mut out = BTreeMap::new();
    match value {
        None => Ok(out),
        Some(Value::Object(map)) => {
            for (name, child) in map {
                let child_body = child.as_object().ok_or_else(|| {
                    SearchError::MappingParseError {
                        pointer: format!("{pointer}/{name}"),
                        detail: "a field mapping must be an object".into(),
                    }
                })?;
                let child_field = if field.is_empty() {
                    name.clone()
                } else {
                    format!("{field}.{name}")
                };
                out.insert(
                    name.clone(),
                    FieldMapper::parse(&child_field, child_body)?,
                );
            }
            Ok(out)
        }
        Some(other) => Err(SearchError::MappingParseError {
            pointer: pointer.to_string(),
            detail: format!("must be an object, got {}", json_kind(other)),
        }),
    }
}

fn children_to_json(children: &BTreeMap<String, FieldMapper>) -> Map<String, Value> {
    children
        .iter()
        .map(|(name, mapper)| (name.clone(), mapper.to_json()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(json: &str) -> Map<String, Value> {
        serde_json::from_str(json).expect("json object")
    }

    /// T018: every named parameter parses.
    #[test]
    fn parses_the_full_parameter_set() {
        let mapper = FieldMapper::parse(
            "title",
            &body(
                r#"{
                    "type": "text",
                    "index": false,
                    "doc_values": true,
                    "store": true,
                    "norms": false,
                    "index_options": "positions",
                    "term_vector": "with_positions_offsets",
                    "eager_global_ordinals": true,
                    "ignore_above": 256,
                    "ignore_malformed": true,
                    "null_value": "unknown",
                    "coerce": false,
                    "analyzer": "standard",
                    "search_analyzer": "english",
                    "search_quote_analyzer": "keyword",
                    "position_increment_gap": 42,
                    "copy_to": ["all"],
                    "meta": {"unit": "tokens"},
                    "fields": {"raw": {"type": "keyword"}}
                }"#,
            ),
        )
        .unwrap();
        assert_eq!(mapper.field_type, FieldTypeId::Text);
        assert!(!mapper.index);
        assert_eq!(mapper.doc_values, Some(true));
        assert!(mapper.store);
        assert_eq!(mapper.norms, Some(false));
        assert_eq!(mapper.index_options.as_deref(), Some("positions"));
        assert_eq!(
            mapper.term_vector.as_deref(),
            Some("with_positions_offsets")
        );
        assert_eq!(mapper.eager_global_ordinals, Some(true));
        assert_eq!(mapper.ignore_above, Some(256));
        assert_eq!(mapper.ignore_malformed, Some(true));
        assert_eq!(mapper.null_value, Some(Value::String("unknown".into())));
        assert_eq!(mapper.coerce, Some(false));
        assert_eq!(mapper.analyzer.as_deref(), Some("standard"));
        assert_eq!(mapper.search_analyzer.as_deref(), Some("english"));
        assert_eq!(mapper.search_quote_analyzer.as_deref(), Some("keyword"));
        assert_eq!(mapper.position_increment_gap, Some(42));
        assert_eq!(mapper.copy_to, vec!["all".to_string()]);
        assert_eq!(mapper.meta, Some(serde_json::json!({"unit": "tokens"})));
        assert_eq!(
            mapper.fields.get("raw").unwrap().field_type,
            FieldTypeId::Keyword
        );
        // Effective capabilities fall back to the type row.
        assert!(mapper.doc_values());
        assert!(!mapper.norms());

        let date = FieldMapper::parse(
            "created",
            &body(r#"{"type": "date", "format": "strict_date_optional_time||epoch_millis"}"#),
        )
        .unwrap();
        assert_eq!(
            date.format.as_deref(),
            Some("strict_date_optional_time||epoch_millis")
        );

        let nested = FieldMapper::parse(
            "comments",
            &body(
                r#"{"type": "nested", "dynamic": "strict", "enabled": true,
                    "properties": {"body": {"type": "text"}}}"#,
            ),
        )
        .unwrap();
        assert_eq!(nested.field_type, FieldTypeId::Nested);
        assert_eq!(nested.dynamic, Some(DynamicMode::Strict));
        assert_eq!(nested.enabled, Some(true));

        let keyword = FieldMapper::parse(
            "tag",
            &body(r#"{"type": "keyword", "normalizer": "lowercase", "value": "x"}"#),
        )
        .unwrap();
        assert_eq!(keyword.normalizer.as_deref(), Some("lowercase"));
        assert_eq!(keyword.value, Some(Value::String("x".into())));

        let object = FieldMapper::parse(
            "author",
            &body(r#"{"properties": {"name": {"type": "keyword"}}}"#),
        )
        .unwrap();
        assert_eq!(object.field_type, FieldTypeId::Object);
    }

    /// T018: an unknown parameter is refused naming field and parameter.
    #[test]
    fn unknown_parameter_is_refused_naming_it() {
        let error = FieldMapper::parse(
            "title",
            &body(r#"{"type": "text", "bogus": 1}"#),
        )
        .unwrap_err();
        assert_eq!(
            error,
            SearchError::UnknownFieldParam {
                field: "title".into(),
                param: "bogus".into(),
            }
        );
        assert!(error.to_string().contains("bogus"));
        assert!(error.to_string().contains("title"));
    }

    /// T018: an unknown type is refused through the registry.
    #[test]
    fn unknown_type_is_refused() {
        let error = FieldMapper::parse("f", &body(r#"{"type": "half_floated"}"#)).unwrap_err();
        assert_eq!(
            error,
            SearchError::UnknownFieldType {
                ty: "half_floated".into(),
                field: "f".into(),
            }
        );
    }

    /// The `dense_vector` spelling is the `knn_vector` row and keeps the
    /// declared spelling, so a refusal can name what the client wrote.
    #[test]
    fn spelling_aliases_keep_the_declared_name() {
        let mapper = FieldMapper::parse(
            "v",
            &body(r#"{"type": "dense_vector", "dimension": 3}"#),
        )
        .unwrap();
        assert_eq!(mapper.field_type, FieldTypeId::KnnVector);
        assert_eq!(mapper.declared_name(), "dense_vector");
        assert_eq!(mapper.to_json()["type"], "dense_vector");

        let flattened =
            FieldMapper::parse("payload", &body(r#"{"type": "flattened"}"#)).unwrap();
        assert_eq!(flattened.field_type, FieldTypeId::FlatObject);
        assert_eq!(flattened.to_json()["type"], "flattened");
    }

    #[test]
    fn structural_and_scalar_mistakes_are_parse_errors() {
        for (json, pointer) in [
            (r#"{"type": 1}"#, "/properties/field/type"),
            (r#"{"type": "object", "index": false}"#, "/properties/field/index"),
            (r#"{"type": "text", "format": "epoch_millis"}"#, "/properties/field/format"),
            (r#"{"type": "alias"}"#, "/properties/field/path"),
            (
                r#"{"type": "keyword", "path": "x"}"#,
                "/properties/field/path",
            ),
            (
                r#"{"type": "keyword", "null_value": {"a": 1}}"#,
                "/properties/field/null_value",
            ),
            (
                r#"{"type": "keyword", "ignore_above": -1}"#,
                "/properties/field/ignore_above",
            ),
            (
                r#"{"type": "keyword", "index_options": "positions"}"#,
                "/properties/field/index_options",
            ),
            (
                r#"{"type": "text", "term_vector": "maybe"}"#,
                "/properties/field/term_vector",
            ),
            (
                r#"{"type": "keyword", "enabled": true}"#,
                "/properties/field/enabled",
            ),
            (
                r#"{"type": "keyword", "meta": 1}"#,
                "/properties/field/meta",
            ),
            (r#"{"properties": 1}"#, "/properties/field/properties"),
            (
                r#"{"type": "keyword", "properties": {"a": {"type": "text"}}}"#,
                "/properties/field/properties",
            ),
        ] {
            let error = FieldMapper::parse("field", &body(json)).unwrap_err();
            assert!(
                matches!(&error, SearchError::MappingParseError { pointer: p, .. } if p == pointer),
                "{json}: {error} with expected pointer {pointer}"
            );
        }

        let error = FieldMapper::parse("field", &body(r#"{"norms": true}"#)).unwrap_err();
        assert!(matches!(error, SearchError::MappingParseError { .. }));
    }

    #[test]
    fn parameter_round_trip_is_stable() {
        let original = FieldMapper::parse(
            "title",
            &body(
                r#"{"type": "text", "norms": false, "doc_values": true,
                    "position_increment_gap": 7, "copy_to": ["all"],
                    "fields": {"raw": {"type": "keyword", "ignore_above": 10}}}"#,
            ),
        )
        .unwrap();
        let encoded = original.to_json();
        let decoded = FieldMapper::parse("title", encoded.as_object().unwrap()).unwrap();
        assert_eq!(decoded, original);
        assert_eq!(decoded.to_json(), encoded);
    }
}
