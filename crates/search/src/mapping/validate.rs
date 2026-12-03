//! Mapping-level validation (`T075`, `FR-OS-404`/`FR-OS-413`/`FR-OS-415`).
//!
//! [`validate_mapping`] checks the rules that need more than one field or a
//! resolved type: `date` format lists, `ignore_above` only on string-indexed
//! fields, `null_value` compatibility, where an analyzer/normalizer belongs,
//! `copy_to` targets, and the mapping-explosion ceilings. Every refusal names
//! the offending field with its JSON pointer, and nested-under-nested stays a
//! legal graph (`FR-OS-405`).
//!
//! The ceilings mirror the documented index limits: 1000 mapped fields, 20
//! object levels, 50 fields under a `nested` boundary and 100 `nested` objects.

use crate::error::SearchError;
use crate::mapping::mapper::FieldMapper;
use crate::mapping::{FieldTypeId, IndexMapping};

/// The date formats this build can actually read (`document::parse_date_text`).
///
/// A `||` list is accepted when every alternative is in this set. A format the
/// parser does not implement is refused rather than silently ignored, because
/// an ignored format would index a different instant than the client asked for.
pub const DATE_FORMATS: &[&str] = &[
    "epoch_millis",
    "strict_date_optional_time",
    "date_optional_time",
    "strict_date",
    "date",
    "yyyy-MM-dd",
    "yyyy-MM-dd'T'HH:mm:ss.SSSZ",
    "yyyy-MM-dd HH:mm:ss",
];

/// Maximum mapped fields in one index.
pub const MAX_FIELDS: usize = 1000;
/// Maximum object nesting depth.
pub const MAX_DEPTH: usize = 20;
/// Maximum fields under `nested` boundaries.
pub const MAX_NESTED_FIELDS: usize = 50;
/// Maximum `nested` objects.
pub const MAX_NESTED_OBJECTS: usize = 100;

/// Validate the whole mapping graph.
pub fn validate_mapping(mapping: &IndexMapping) -> Result<(), SearchError> {
    let mut stats = Stats::default();
    let mut errors: Vec<SearchError> = Vec::new();
    walk(mapping.properties(), "", 0, mapping, &mut stats, &mut errors);
    if let Some(error) = errors.into_iter().next() {
        return Err(error);
    }
    if stats.fields > MAX_FIELDS {
        return Err(limit_error(
            "total_fields",
            stats.fields,
            MAX_FIELDS,
            "the index maps more fields than the documented ceiling",
        ));
    }
    if stats.nested_fields > MAX_NESTED_FIELDS {
        return Err(limit_error(
            "nested_fields",
            stats.nested_fields,
            MAX_NESTED_FIELDS,
            "more fields live under a nested boundary than the documented ceiling",
        ));
    }
    if stats.nested_objects > MAX_NESTED_OBJECTS {
        return Err(limit_error(
            "nested_objects",
            stats.nested_objects,
            MAX_NESTED_OBJECTS,
            "the index declares more nested objects than the documented ceiling",
        ));
    }
    Ok(())
}

fn limit_error(limit: &str, actual: usize, max: usize, detail: &str) -> SearchError {
    SearchError::IllegalArgument {
        reason: format!("index [mapping] exceeds [{limit}] limit of [{max}] (found {actual}): {detail}"),
    }
}

#[derive(Default)]
struct Stats {
    fields: usize,
    nested_fields: usize,
    nested_objects: usize,
}

fn pointer(path: &str) -> String {
    format!("/properties/{}", path.replace('.', "/properties/"))
}

fn walk(
    properties: &std::collections::BTreeMap<String, FieldMapper>,
    prefix: &str,
    depth: usize,
    mapping: &IndexMapping,
    stats: &mut Stats,
    errors: &mut Vec<SearchError>,
) {
    for (name, mapper) in properties {
        let path = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}.{name}")
        };
        stats.fields += 1;
        let under_nested = prefix_is_under_nested(mapping, &path);
        if under_nested {
            stats.nested_fields += 1;
        }

        if depth > MAX_DEPTH {
            errors.push(SearchError::MappingParseError {
                pointer: pointer(&path),
                detail: format!(
                    "field [{path}] nests deeper than the documented [{MAX_DEPTH}] object levels"
                ),
            });
        }

        if mapper.field_type == FieldTypeId::Nested {
            stats.nested_objects += 1;
        }

        validate_field(&path, mapper, mapping, errors);

        walk(
            &mapper.properties,
            &path,
            depth + 1,
            mapping,
            stats,
            errors,
        );
        walk(
            &mapper.fields,
            &path,
            depth + 1,
            mapping,
            stats,
            errors,
        );
    }
}

fn prefix_is_under_nested(mapping: &IndexMapping, path: &str) -> bool {
    let parent = match path.rsplit_once('.') {
        Some((parent, _)) => parent,
        None => return false,
    };
    mapping.nested_ancestor(parent).is_some()
}

fn validate_field(
    path: &str,
    mapper: &FieldMapper,
    mapping: &IndexMapping,
    errors: &mut Vec<SearchError>,
) {
    let ty = mapper.field_type;
    let field_pointer = pointer(path);

    // A declared-but-later datatype is structurally checked and then refused
    // by name in `create` with its capability row. Its own parameters belong to
    // the increment that serves it; applying this increment's rules to them
    // would refuse `dims` as an analyzer problem instead of naming the row.
    if !ty.is_ready() {
        return;
    }

    // A `knn_vector` field is answered from its `VECTOR` section and the native
    // projection; it has no doc values and is never sorted or aggregated.
    if ty == FieldTypeId::KnnVector {
        if !mapper.index {
            errors.push(SearchError::MappingParseError {
                pointer: format!("{field_pointer}/index"),
                detail: format!(
                    "`index` must be true on knn_vector field [{path}]; a vector field is \
                     searched, not stored only"
                ),
            });
        }
        if mapper.doc_values == Some(true) {
            errors.push(SearchError::MappingParseError {
                pointer: format!("{field_pointer}/doc_values"),
                detail: format!(
                    "`doc_values` is not valid on knn_vector field [{path}]; vectors are \
                     answered from the VECTOR section"
                ),
            });
        }
        if mapper.norms == Some(true) {
            errors.push(SearchError::MappingParseError {
                pointer: format!("{field_pointer}/norms"),
                detail: format!(
                    "`norms` is not valid on knn_vector field [{path}]; there is no text \
                     scoring to normalise"
                ),
            });
        }
    }

    if let Some(limit) = mapper.ignore_above {
        if !string_indexed(ty) {
            errors.push(SearchError::MappingParseError {
                pointer: format!("{field_pointer}/ignore_above"),
                detail: format!(
                    "`ignore_above` is only valid on a string-indexed field, not [{path}] of type [{ty}] ({limit})"
                ),
            });
        }
    }

    if let Some(value) = &mapper.null_value {
        if !null_value_fits(ty, value) {
            errors.push(SearchError::MappingParseError {
                pointer: format!("{field_pointer}/null_value"),
                detail: format!(
                    "`null_value` [{value}] is not compatible with field [{path}] of type [{ty}]"
                ),
            });
        }
    }

    if let Some(format) = &mapper.format {
        for candidate in format.split("||") {
            let candidate = candidate.trim();
            if candidate.is_empty() || !DATE_FORMATS.contains(&candidate) {
                errors.push(SearchError::MappingParseError {
                    pointer: format!("{field_pointer}/format"),
                    detail: format!(
                        "format [{candidate}] on field [{path}] is not one of [{}]",
                        DATE_FORMATS.join(", ")
                    ),
                });
                break;
            }
        }
    }

    for (param, declared) in [
        ("analyzer", mapper.analyzer.as_ref()),
        ("search_analyzer", mapper.search_analyzer.as_ref()),
        ("search_quote_analyzer", mapper.search_quote_analyzer.as_ref()),
    ] {
        if declared.is_some() && ty != FieldTypeId::Text {
            errors.push(SearchError::MappingParseError {
                pointer: format!("{field_pointer}/{param}"),
                detail: format!("`{param}` is only valid on a text field, not [{path}] of type [{ty}]"),
            });
        }
    }
    if mapper.normalizer.is_some() && !keyword_like(ty) {
        errors.push(SearchError::MappingParseError {
            pointer: format!("{field_pointer}/normalizer"),
            detail: format!(
                "`normalizer` is only valid on a keyword-like field, not [{path}] of type [{ty}]"
            ),
        });
    }
    if mapper.position_increment_gap.is_some() && ty != FieldTypeId::Text {
        errors.push(SearchError::MappingParseError {
            pointer: format!("{field_pointer}/position_increment_gap"),
            detail: format!(
                "`position_increment_gap` is only valid on a text field, not [{path}] of type [{ty}]"
            ),
        });
    }
    if mapper.value.is_some() && ty != FieldTypeId::ConstantKeyword {
        errors.push(SearchError::MappingParseError {
            pointer: format!("{field_pointer}/value"),
            detail: format!(
                "`value` is only valid on a constant_keyword field, not [{path}] of type [{ty}]"
            ),
        });
    }
    if mapper.scaling_factor.is_some() && ty != FieldTypeId::ScaledFloat {
        errors.push(SearchError::MappingParseError {
            pointer: format!("{field_pointer}/scaling_factor"),
            detail: format!(
                "`scaling_factor` is only valid on a scaled_float field, not [{path}] of type [{ty}]"
            ),
        });
    }

    for target in &mapper.copy_to {
        match mapping.get(target) {
            None => errors.push(SearchError::MappingParseError {
                pointer: format!("{field_pointer}/copy_to"),
                detail: format!("`copy_to` target [{target}] on field [{path}] is not a mapped field"),
            }),
            Some(found) if found.field_type.is_object_like() => {
                errors.push(SearchError::MappingParseError {
                    pointer: format!("{field_pointer}/copy_to"),
                    detail: format!(
                        "`copy_to` target [{target}] on field [{path}] is an object; copy_to targets a leaf field"
                    ),
                })
            }
            Some(_) => {}
        }
    }
}

fn string_indexed(ty: FieldTypeId) -> bool {
    matches!(
        ty,
        FieldTypeId::Text
            | FieldTypeId::Keyword
            | FieldTypeId::ConstantKeyword
            | FieldTypeId::Wildcard
            | FieldTypeId::Ip
    )
}

fn keyword_like(ty: FieldTypeId) -> bool {
    matches!(
        ty,
        FieldTypeId::Keyword | FieldTypeId::ConstantKeyword | FieldTypeId::Wildcard
    )
}

fn null_value_fits(ty: FieldTypeId, value: &serde_json::Value) -> bool {
    use serde_json::Value;
    match ty {
        FieldTypeId::Long
        | FieldTypeId::Integer
        | FieldTypeId::Short
        | FieldTypeId::Byte
        | FieldTypeId::Double
        | FieldTypeId::Float
        | FieldTypeId::HalfFloat
        | FieldTypeId::ScaledFloat
        | FieldTypeId::UnsignedLong => value.is_number(),
        FieldTypeId::Boolean => value.is_boolean(),
        FieldTypeId::Date | FieldTypeId::DateNanos => value.is_string() || value.is_number(),
        FieldTypeId::Text
        | FieldTypeId::Keyword
        | FieldTypeId::ConstantKeyword
        | FieldTypeId::Wildcard
        | FieldTypeId::Ip => value.is_string(),
        FieldTypeId::Alias | FieldTypeId::Object | FieldTypeId::Nested => false,
        _ => matches!(value, Value::String(_) | Value::Number(_) | Value::Bool(_)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mapping(json: &str) -> IndexMapping {
        IndexMapping::from_json(&serde_json::from_str(json).unwrap()).unwrap()
    }

    /// T075: the accepted formats and the refused ones are named per field.
    #[test]
    fn date_format_lists_are_validated() {
        mapping(
            r#"{"properties": {
                "created": {"type": "date", "format": "strict_date_optional_time||epoch_millis"}
            }}"#,
        )
        .validate()
        .unwrap();

        let error = mapping(
            r#"{"properties": {"created": {"type": "date", "format": "epoch_jiffies"}}}"#,
        )
        .validate()
        .unwrap_err();
        assert!(error.to_string().contains("created"), "{error}");
        assert!(error.to_string().contains("epoch_jiffies"), "{error}");
        assert_eq!(error.code(), "mapper_parsing_exception");
    }

    /// T075: `ignore_above` only where the field is indexed as a string.
    #[test]
    fn ignore_above_is_refused_on_non_string_fields() {
        let error = mapping(
            r#"{"properties": {"count": {"type": "long", "ignore_above": 10}}}"#,
        )
        .validate()
        .unwrap_err();
        assert!(error.to_string().contains("count"), "{error}");
        assert!(error.to_string().contains("ignore_above"), "{error}");

        mapping(
            r#"{"properties": {
                "tag": {"type": "keyword", "ignore_above": 10},
                "ip": {"type": "ip", "ignore_above": 45}
            }}"#,
        )
        .validate()
        .unwrap();
    }

    /// T075: a `null_value` must fit the declared type.
    #[test]
    fn null_value_must_fit_the_type() {
        mapping(
            r#"{"properties": {
                "views": {"type": "long", "null_value": 0},
                "active": {"type": "boolean", "null_value": false},
                "label": {"type": "keyword", "null_value": "unknown"}
            }}"#,
        )
        .validate()
        .unwrap();

        let error = mapping(
            r#"{"properties": {"views": {"type": "long", "null_value": "zero"}}}"#,
        )
        .validate()
        .unwrap_err();
        assert!(error.to_string().contains("views"), "{error}");
        assert!(error.to_string().contains("null_value"), "{error}");
    }

    /// T075: analyzers belong to text, normalizers to keyword-like fields.
    #[test]
    fn analysis_parameters_are_checked_against_the_type() {
        let error = mapping(
            r#"{"properties": {"tag": {"type": "keyword", "analyzer": "english"}}}"#,
        )
        .validate()
        .unwrap_err();
        assert!(error.to_string().contains("analyzer"), "{error}");

        let error = mapping(
            r#"{"properties": {"body": {"type": "text", "normalizer": "lowercase"}}}"#,
        )
        .validate()
        .unwrap_err();
        assert!(error.to_string().contains("normalizer"), "{error}");

        mapping(
            r#"{"properties": {
                "body": {"type": "text", "analyzer": "standard", "search_analyzer": "english",
                         "search_quote_analyzer": "keyword", "position_increment_gap": 100},
                "tag": {"type": "keyword", "normalizer": "lowercase"}
            }}"#,
        )
        .validate()
        .unwrap();
    }

    /// T075: `copy_to` must name a mapped leaf, and nested-under-nested stays
    /// a legal graph.
    #[test]
    fn copy_to_targets_and_nested_graphs() {
        mapping(
            r#"{"properties": {
                "first": {"type": "text", "copy_to": "full"},
                "last": {"type": "text", "copy_to": "full"},
                "full": {"type": "text"}
            }}"#,
        )
        .validate()
        .unwrap();

        let error = mapping(
            r#"{"properties": {"first": {"type": "text", "copy_to": "absent"}}}"#,
        )
        .validate()
        .unwrap_err();
        assert!(error.to_string().contains("absent"), "{error}");

        mapping(
            r#"{"properties": {
                "a": {"type": "nested", "properties": {
                    "b": {"type": "nested", "properties": {"c": {"type": "keyword"}}}
                }}
            }}"#,
        )
        .validate()
        .unwrap();
    }

    #[test]
    fn explosion_ceilings_are_enforced() {
        let mut fields = Vec::new();
        for index in 0..=MAX_FIELDS {
            fields.push(format!("\"f{index}\": {{\"type\": \"keyword\"}}"));
        }
        let json = format!("{{\"properties\": {{{}}}}}", fields.join(","));
        let error = mapping(&json).validate().unwrap_err();
        assert!(error.to_string().contains("total_fields"), "{error}");
    }
}
