//! The full field-parameter table (`T073`, `FR-OS-402`/`FR-OS-405`/`FR-OS-414`).
//!
//! [`FIELD_PARAMETERS`] is the one authoritative list of parameter names a
//! mapping body may carry. [`ensure_known`] refuses anything else as
//! [`SearchError::UnknownFieldParam`] naming the field and the parameter, and the
//! typed helpers below turn a JSON value into the declared Rust shape or a
//! pointer-precise [`SearchError::MappingParseError`]. No parameter is silently
//! dropped: every accepted name is stored on the mapper and round-trips through
//! `to_json`.

use serde_json::{Map, Value};

use crate::error::SearchError;

/// Every parameter the mapper implements. `fields`/`properties` are structure,
/// not scalars, but they are named here so the unknown-parameter refusal has one
/// authoritative list.
pub const FIELD_PARAMETERS: &[&str] = &[
    // identity and structure
    "type",
    "fields",
    "properties",
    "path",
    "dynamic",
    "enabled",
    // indexing / doc values
    "index",
    "doc_values",
    "store",
    "norms",
    "index_options",
    "term_vector",
    "similarity",
    "eager_global_ordinals",
    // values
    "ignore_above",
    "ignore_malformed",
    "null_value",
    "coerce",
    "scaling_factor",
    "format",
    "value",
    "copy_to",
    // analysis
    "analyzer",
    "search_analyzer",
    "search_quote_analyzer",
    "normalizer",
    "position_increment_gap",
    // time series (declared; create-index refuses the series itself by name)
    "time_series_dimension",
    "time_series_metric",
    // free-form field metadata
    "meta",
];

/// The legal `term_vector` values.
pub const TERM_VECTOR_VALUES: &[&str] = &[
    "no",
    "yes",
    "with_positions",
    "with_offsets",
    "with_positions_offsets",
];

/// The legal `time_series_metric` values.
pub const TIME_SERIES_METRICS: &[&str] = &["gauge", "counter", "histogram"];

/// Parameters that belong to a datatype this build declares but does not serve
/// yet. They are accepted (and round-tripped) only on a field whose registry
/// row is not ready; create-index then refuses the field by name with its
/// capability-matrix row, so no document ever carries them.
pub const LATER_TYPE_PARAMETERS: &[&str] = &[
    "dims",
    "element_type",
    "space_type",
    "max_input_length",
    "contexts",
    "relations",
    "positive_score_impact",
    "max_shingle_size",
];

/// Parameters of the served `knn_vector`/`dense_vector` mapping (`T129`).
///
/// They are kept out of [`FIELD_PARAMETERS`] so a *different* datatype cannot
/// silently accept a vector parameter it would then drop; the mapper allows
/// them only on a `knn_vector` field.
pub const VECTOR_PARAMETERS: &[&str] = &[
    "dimension",
    "dims",
    "element_type",
    "space_type",
    "method",
    "data_type",
    "mode",
    "compression",
];

/// Refuse a parameter name that is not in [`FIELD_PARAMETERS`].
pub fn ensure_known(field: &str, body: &Map<String, Value>) -> Result<(), SearchError> {
    ensure_known_for(field, true, body)
}

/// [`ensure_known`] with the resolved row's readiness: a later-increment row
/// also accepts its own [`LATER_TYPE_PARAMETERS`].
pub fn ensure_known_for(
    field: &str,
    ready: bool,
    body: &Map<String, Value>,
) -> Result<(), SearchError> {
    for key in body.keys() {
        if FIELD_PARAMETERS.contains(&key.as_str())
            || (!ready && LATER_TYPE_PARAMETERS.contains(&key.as_str()))
        {
            continue;
        }
        return Err(SearchError::UnknownFieldParam {
            field: field.to_string(),
            param: key.clone(),
        });
    }
    Ok(())
}

/// [`ensure_known_for`] with the resolved datatype, so a `knn_vector` field
/// accepts exactly [`VECTOR_PARAMETERS`] (and no other datatype does).
pub fn ensure_known_for_field(
    field: &str,
    field_type: crate::mapping::FieldTypeId,
    body: &Map<String, Value>,
) -> Result<(), SearchError> {
    let ready = field_type.is_ready();
    for key in body.keys() {
        let vector_parameter = field_type == crate::mapping::FieldTypeId::KnnVector
            && VECTOR_PARAMETERS.contains(&key.as_str());
        if FIELD_PARAMETERS.contains(&key.as_str())
            || vector_parameter
            || (!ready && LATER_TYPE_PARAMETERS.contains(&key.as_str()))
        {
            continue;
        }
        return Err(SearchError::UnknownFieldParam {
            field: field.to_string(),
            param: key.clone(),
        });
    }
    Ok(())
}

/// A boolean parameter, or `None` when absent.
pub fn optional_bool(
    body: &Map<String, Value>,
    pointer: &str,
    param: &str,
) -> Result<Option<bool>, SearchError> {
    match body.get(param) {
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(other) => Err(type_error(pointer, param, "a boolean", other)),
        None => Ok(None),
    }
}

/// A non-empty string parameter, or `None` when absent.
pub fn optional_string(
    body: &Map<String, Value>,
    pointer: &str,
    param: &str,
) -> Result<Option<String>, SearchError> {
    match body.get(param) {
        Some(Value::String(value)) if !value.is_empty() => Ok(Some(value.clone())),
        Some(Value::String(_)) => Err(SearchError::MappingParseError {
            pointer: format!("{pointer}/{param}"),
            detail: format!("{param} must be a non-empty string"),
        }),
        Some(other) => Err(type_error(pointer, param, "a string", other)),
        None => Ok(None),
    }
}

/// One of `allowed` or a refusal naming the parameter and the value.
pub fn optional_enum(
    body: &Map<String, Value>,
    pointer: &str,
    param: &str,
    allowed: &[&str],
) -> Result<Option<String>, SearchError> {
    match optional_string(body, pointer, param)? {
        Some(value) if allowed.contains(&value.as_str()) => Ok(Some(value)),
        Some(value) => Err(SearchError::MappingParseError {
            pointer: format!("{pointer}/{param}"),
            detail: format!(
                "{param} [{value}] is not one of [{}]",
                allowed.join(", ")
            ),
        }),
        None => Ok(None),
    }
}

/// A non-negative integer parameter.
pub fn optional_u32(
    body: &Map<String, Value>,
    pointer: &str,
    param: &str,
) -> Result<Option<u32>, SearchError> {
    match body.get(param) {
        Some(Value::Number(number)) => match number.as_u64() {
            Some(value) if value <= u32::MAX as u64 => Ok(Some(value as u32)),
            _ => Err(SearchError::MappingParseError {
                pointer: format!("{pointer}/{param}"),
                detail: format!("{param} must be a non-negative integer"),
            }),
        },
        Some(other) => Err(type_error(pointer, param, "a non-negative integer", other)),
        None => Ok(None),
    }
}

/// A finite, strictly positive floating-point parameter.
pub fn optional_positive_f64(
    body: &Map<String, Value>,
    pointer: &str,
    param: &str,
) -> Result<Option<f64>, SearchError> {
    match body.get(param) {
        Some(Value::Number(number)) => match number.as_f64() {
            Some(value) if value.is_finite() && value > 0.0 => Ok(Some(value)),
            _ => Err(SearchError::MappingParseError {
                pointer: format!("{pointer}/{param}"),
                detail: format!("{param} must be a positive finite number"),
            }),
        },
        Some(other) => Err(type_error(pointer, param, "a positive number", other)),
        None => Ok(None),
    }
}

/// A scalar (`string`/`number`/`boolean`) parameter; objects and arrays are
/// refused.
pub fn optional_scalar(
    body: &Map<String, Value>,
    pointer: &str,
    param: &str,
) -> Result<Option<Value>, SearchError> {
    match body.get(param) {
        Some(Value::Null) | None => Ok(None),
        Some(value) if value.is_string() || value.is_number() || value.is_boolean() => {
            Ok(Some(value.clone()))
        }
        Some(other) => Err(SearchError::MappingParseError {
            pointer: format!("{pointer}/{param}"),
            detail: format!("{param} must be a scalar, got {}", json_kind(other)),
        }),
    }
}

/// `copy_to`: one name or an array of names.
pub fn string_list_param(
    body: &Map<String, Value>,
    pointer: &str,
    param: &str,
) -> Result<Vec<String>, SearchError> {
    match body.get(param) {
        None => Ok(Vec::new()),
        Some(Value::String(name)) if !name.is_empty() => Ok(vec![name.clone()]),
        Some(Value::Array(items)) => {
            let mut names = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::String(name) if !name.is_empty() => names.push(name.clone()),
                    _ => {
                        return Err(SearchError::MappingParseError {
                            pointer: format!("{pointer}/{param}"),
                            detail: format!("{param} must contain non-empty field names"),
                        })
                    }
                }
            }
            if names.is_empty() {
                return Err(SearchError::MappingParseError {
                    pointer: format!("{pointer}/{param}"),
                    detail: format!("{param} must name at least one field"),
                });
            }
            Ok(names)
        }
        Some(other) => Err(type_error(pointer, param, "a field name or array", other)),
    }
}

/// Validate `index_options` against the datatype row.
pub fn validate_index_options(
    field: &str,
    pointer: &str,
    value: &str,
    row: &crate::mapping::FieldType,
) -> Result<(), SearchError> {
    if row.index_options.contains(&value) {
        return Ok(());
    }
    Err(SearchError::MappingParseError {
        pointer: format!("{pointer}/index_options"),
        detail: format!(
            "index_options [{value}] is not valid on field [{field}] of type [{}]; legal values: [{}]",
            row.name,
            row.index_options.join(", ")
        ),
    })
}

/// The JSON kind name used in error details.
pub fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn type_error(pointer: &str, param: &str, expected: &str, other: &Value) -> SearchError {
    SearchError::MappingParseError {
        pointer: format!("{pointer}/{param}"),
        detail: format!("{param} must be {expected}, got {}", json_kind(other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(json: &str) -> Map<String, Value> {
        serde_json::from_str(json).expect("json object")
    }

    #[test]
    fn every_documented_parameter_is_named() {
        for name in [
            "type", "fields", "copy_to", "analyzer", "search_analyzer",
            "search_quote_analyzer", "normalizer", "index_options", "term_vector",
            "coerce", "scaling_factor", "ignore_malformed", "time_series_dimension",
            "time_series_metric", "eager_global_ordinals", "meta",
        ] {
            assert!(FIELD_PARAMETERS.contains(&name), "{name} missing");
        }
    }

    #[test]
    fn unknown_parameter_is_refused_naming_field_and_param() {
        let error = ensure_known("title", &body(r#"{"type":"text","nope":1}"#)).unwrap_err();
        assert_eq!(
            error,
            SearchError::UnknownFieldParam {
                field: "title".into(),
                param: "nope".into(),
            }
        );
    }

    #[test]
    fn typed_helpers_accept_or_refuse_precisely() {
        let object = body(
            r#"{"copy_to": ["a", "b"], "index_options": "positions",
                "term_vector": "with_positions_offsets", "time_series_metric": "gauge",
                "scaling_factor": 100, "ignore_above": 256}"#,
        );
        assert_eq!(
            string_list_param(&object, "/p", "copy_to").unwrap(),
            vec!["a".to_string(), "b".to_string()]
        );
        assert_eq!(
            optional_enum(&object, "/p", "term_vector", TERM_VECTOR_VALUES).unwrap(),
            Some("with_positions_offsets".into())
        );
        assert_eq!(
            optional_enum(&object, "/p", "time_series_metric", TIME_SERIES_METRICS).unwrap(),
            Some("gauge".into())
        );
        assert_eq!(optional_positive_f64(&object, "/p", "scaling_factor").unwrap(), Some(100.0));
        assert_eq!(optional_u32(&object, "/p", "ignore_above").unwrap(), Some(256));

        let bad = body(r#"{"term_vector": "maybe"}"#);
        let error = optional_enum(&bad, "/p", "term_vector", TERM_VECTOR_VALUES).unwrap_err();
        assert!(error.to_string().contains("term_vector"));
    }
}
