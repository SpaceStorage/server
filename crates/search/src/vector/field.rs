//! `knn_vector`/`dense_vector` mapping (`T129`/`T130`;
//! `FR-OS-801`/`FR-OS-802`/`FR-OS-815`).
//!
//! One parsed field declaration, stored on the [`crate::mapping::FieldMapper`]
//! and reported by `_mapping` and `_field_caps`. The document side reads it when
//! it builds the `VECTOR` segment section, and the projection layer reads it to
//! create the native vector collection — so the two cannot disagree about the
//! dimension or the space type.
//!
//! ## Declared method → native index
//!
//! | `method.name` | `method.engine` | native index |
//! |---|---|---|
//! | `hnsw` (default) | `lucene` / `faiss` | `IndexKind::Hnsw` |
//! | `flat` / `brute_force` / `exact` | any | `IndexKind::Plain` |
//!
//! `ivf`, `pq`, `disk_ann`, `scann` and any other engine have no native
//! equivalent wired into this build, so they are refused naming the combination
//! (capability row `OS-D8-002`) instead of approximating one.

use std::collections::BTreeMap;

use serde_json::{Map, Value};
use spacestorage_types::{VectorDatatype, VectorMetric};
use spacestorage_vector::model::named_vector::{IndexKind, NamedVector, QuantizationMode, QuantizationSetting};

use crate::error::SearchError;

/// The capability-matrix row for a vector mapping this build does not serve.
pub const UNSUPPORTED_VECTOR_ROW: &str = "OS-D8-002";
/// The smallest and largest dimension the native engine addresses.
pub const MIN_DIMS: u32 = 1;
pub const MAX_DIMS: u32 = 65_536;

/// The documented `space_type` vocabulary this build serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpaceType {
    /// `l2` / `euclid` / `euclidean`.
    L2,
    /// `inner_product` / `innerproduct` / `dot_product`.
    InnerProduct,
    /// `cosine` / `cosinesimil`.
    Cosine,
}

impl SpaceType {
    /// The canonical spelling the mapping reports.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::L2 => "l2",
            Self::InnerProduct => "inner_product",
            Self::Cosine => "cosine",
        }
    }

    /// Parse one documented spelling (the Lucene/ES aliases included).
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "l2" | "euclid" | "euclidean" | "l2_norm" => Some(Self::L2),
            "inner_product" | "innerproduct" | "dot_product" | "dot" => Some(Self::InnerProduct),
            "cosine" | "cosinesimil" | "cosinesimilarity" => Some(Self::Cosine),
            _ => None,
        }
    }

    /// The engine's metric vocabulary (no parallel metric list).
    pub fn metric(self) -> VectorMetric {
        match self {
            Self::L2 => VectorMetric::Euclid,
            Self::InnerProduct => VectorMetric::Dot,
            Self::Cosine => VectorMetric::Cosine,
        }
    }
}

/// The parsed `method` block.
#[derive(Debug, Clone, PartialEq)]
pub struct VectorMethod {
    /// The declared `method.name` (`hnsw` when absent).
    pub name: String,
    /// The declared `method.engine` (`lucene` when absent).
    pub engine: String,
    /// `method.space_type`, when it was declared here rather than as
    /// `similarity`.
    pub space_type: Option<SpaceType>,
    /// `method.parameters` (`m`, `ef_construction`, `ef_search`, `encoder`).
    pub parameters: BTreeMap<String, Value>,
}

/// One validated `knn_vector`/`dense_vector` field declaration.
#[derive(Debug, Clone, PartialEq)]
pub struct VectorFieldSpec {
    pub dimension: u32,
    pub space_type: SpaceType,
    pub method: VectorMethod,
    pub index_kind: IndexKind,
    pub datatype: VectorDatatype,
    /// The declared `data_type` spelling, for the mapping round-trip.
    pub data_type: String,
    pub mode: Option<String>,
    pub compression: Option<String>,
    /// `encoder`/`compression` projected onto the engine's quantization mode.
    pub quantization: Option<QuantizationMode>,
}

impl VectorFieldSpec {
    /// Parse one mapping body. `field` is the path used in every refusal and
    /// `pointer` its JSON pointer.
    pub fn from_mapping(
        field: &str,
        pointer: &str,
        body: &Map<String, Value>,
    ) -> Result<Self, SearchError> {
        let dimension = dimension(field, pointer, body)?;

        let method = parse_method(field, pointer, body.get("method"))?;

        let similarity = match body.get("similarity") {
            None | Some(Value::Null) => None,
            Some(Value::String(name)) => Some(space_type(field, pointer, name)?),
            Some(other) => {
                return Err(type_error(
                    &format!("{pointer}/similarity"),
                    "a string",
                    other,
                ))
            }
        };
        let space_type = match (similarity, method.space_type) {
            (Some(declared), Some(in_method)) if declared != in_method => {
                return Err(SearchError::MappingParseError {
                    pointer: format!("{pointer}/method/space_type"),
                    detail: format!(
                        "field [{field}] declares similarity [{}] and method.space_type [{}]; \
                         they must agree",
                        declared.as_str(),
                        in_method.as_str()
                    ),
                })
            }
            (Some(declared), _) => declared,
            (None, Some(in_method)) => in_method,
            (None, None) => SpaceType::L2,
        };

        let index_kind = native_index(field, pointer, &method)?;

        let (datatype, data_type) = match body.get("data_type").or_else(|| body.get("element_type")) {
            None | Some(Value::Null) => (VectorDatatype::Float32, "float".to_string()),
            Some(Value::String(name)) => match name.trim().to_ascii_lowercase().as_str() {
                "float" | "float32" | "f32" => (VectorDatatype::Float32, "float".to_string()),
                "byte" | "uint8" | "u8" => (VectorDatatype::Uint8, "byte".to_string()),
                other => {
                    return Err(unsupported(
                        format!("{pointer}/data_type"),
                        format!(
                            "data_type [{other}] on field [{field}] has no native vector \
                             representation in this build"
                        ),
                    ))
                }
            },
            Some(other) => {
                return Err(type_error(&format!("{pointer}/data_type"), "a string", other))
            }
        };

        let mode = match body.get("mode") {
            None | Some(Value::Null) => None,
            Some(Value::String(name)) => match name.trim().to_ascii_lowercase().as_str() {
                "in_memory" | "on_disk" => Some(name.trim().to_ascii_lowercase()),
                other => {
                    return Err(SearchError::MappingParseError {
                        pointer: format!("{pointer}/mode"),
                        detail: format!(
                            "mode [{other}] on field [{field}] is not one of [in_memory, on_disk]"
                        ),
                    })
                }
            },
            Some(other) => return Err(type_error(&format!("{pointer}/mode"), "a string", other)),
        };

        let (compression, compression_mode) = match body.get("compression") {
            None | Some(Value::Null) => (None, None),
            Some(Value::String(name)) => {
                let normalised = name.trim().to_ascii_lowercase();
                let mode = match normalised.as_str() {
                    "flat" | "none" => None,
                    "scalar_quantized" | "scalar" | "int8" => Some(QuantizationMode::ScalarInt8),
                    "binary" => Some(QuantizationMode::Binary),
                    "pq" | "product" => Some(QuantizationMode::Product),
                    other => {
                        return Err(unsupported(
                            format!("{pointer}/compression"),
                            format!(
                                "compression [{other}] on field [{field}] has no native \
                                 quantization mode in this build"
                            ),
                        ))
                    }
                };
                (Some(normalised), mode)
            }
            Some(other) => {
                return Err(type_error(&format!("{pointer}/compression"), "a string", other))
            }
        };

        let quantization = match (&method.parameters.get("encoder"), compression_mode) {
            (None, mode) => mode,
            (Some(Value::String(encoder)), None) => match encoder.trim().to_ascii_lowercase().as_str()
            {
                "flat" | "none" => None,
                "scalar_quantized" | "scalar" | "int8" => Some(QuantizationMode::ScalarInt8),
                "binary" => Some(QuantizationMode::Binary),
                "pq" | "product" => Some(QuantizationMode::Product),
                other => {
                    return Err(unsupported(
                        format!("{pointer}/method/parameters/encoder"),
                        format!(
                            "encoder [{other}] on field [{field}] has no native quantization \
                             mode in this build"
                        ),
                    ))
                }
            },
            (Some(other), _) => {
                return Err(type_error(
                    &format!("{pointer}/method/parameters/encoder"),
                    "a string",
                    other,
                ))
            }
        };

        Ok(Self {
            dimension,
            space_type,
            method,
            index_kind,
            datatype,
            data_type,
            mode,
            compression,
            quantization,
        })
    }

    /// The engine's named-vector declaration for this field.
    pub fn named_vector(&self, field: &str) -> NamedVector {
        NamedVector {
            name: field.to_string(),
            dimension: self.dimension,
            metric: self.space_type.metric(),
            datatype: self.datatype,
            index: self.index_kind,
            quantization: self.quantization.map(|mode| QuantizationSetting {
                mode,
                rescore: true,
                oversampling: 2.0,
                ignore: false,
            }),
            cosine_preprocessing: self.space_type == SpaceType::Cosine,
        }
    }

    /// Write the vector parameters into a mapping body (the inverse of
    /// [`Self::from_mapping`]).
    pub fn write_json(&self, body: &mut Map<String, Value>) {
        body.insert("dimension".into(), Value::from(self.dimension));
        body.insert(
            "similarity".into(),
            Value::String(self.space_type.as_str().into()),
        );
        let mut method = Map::new();
        method.insert("name".into(), Value::String(self.method.name.clone()));
        method.insert("engine".into(), Value::String(self.method.engine.clone()));
        method.insert(
            "space_type".into(),
            Value::String(self.space_type.as_str().into()),
        );
        if !self.method.parameters.is_empty() {
            method.insert(
                "parameters".into(),
                Value::Object(self.method.parameters.clone().into_iter().collect()),
            );
        }
        body.insert("method".into(), Value::Object(method));
        body.insert("data_type".into(), Value::String(self.data_type.clone()));
        if let Some(mode) = &self.mode {
            body.insert("mode".into(), Value::String(mode.clone()));
        }
        if let Some(compression) = &self.compression {
            body.insert("compression".into(), Value::String(compression.clone()));
        }
    }
}

fn dimension(field: &str, pointer: &str, body: &Map<String, Value>) -> Result<u32, SearchError> {
    let declared = ["dimension", "dims"]
        .iter()
        .filter_map(|key| body.get(*key).map(|value| (*key, value)))
        .collect::<Vec<_>>();
    let Some((_, _value)) = declared.first() else {
        return Err(SearchError::MappingParseError {
            pointer: format!("{pointer}/dimension"),
            detail: format!(
                "field [{field}] of type knn_vector requires a positive [dimension] (or [dims])"
            ),
        });
    };
    let mut parsed = None;
    for (key, value) in declared {
        let Some(number) = value.as_u64() else {
            return Err(type_error(
                &format!("{pointer}/{key}"),
                "a positive integer",
                value,
            ));
        };
        if !(u64::from(MIN_DIMS)..=u64::from(MAX_DIMS)).contains(&number) {
            return Err(SearchError::MappingParseError {
                pointer: format!("{pointer}/{key}"),
                detail: format!(
                    "field [{field}] dimension [{number}] is outside [{MIN_DIMS}, {MAX_DIMS}]"
                ),
            });
        }
        match parsed {
            None => parsed = Some(number as u32),
            Some(first) if first != number as u32 => {
                return Err(SearchError::MappingParseError {
                    pointer: format!("{pointer}/{key}"),
                    detail: format!(
                        "field [{field}] declares dimension [{first}] and {key} [{number}]; \
                         they must agree"
                    ),
                })
            }
            Some(_) => {}
        }
    }
    Ok(parsed.expect("at least one declaration"))
}

fn parse_method(
    field: &str,
    pointer: &str,
    value: Option<&Value>,
) -> Result<VectorMethod, SearchError> {
    let at = format!("{pointer}/method");
    let Some(value) = value else {
        return Ok(VectorMethod {
            name: "hnsw".into(),
            engine: "lucene".into(),
            space_type: None,
            parameters: BTreeMap::new(),
        });
    };
    let Some(object) = value.as_object() else {
        return Err(type_error(&at, "an object", value));
    };
    let name = match object.get("name") {
        None | Some(Value::Null) => "hnsw".to_string(),
        Some(Value::String(name)) => name.trim().to_ascii_lowercase(),
        Some(other) => return Err(type_error(&format!("{at}/name"), "a string", other)),
    };
    let engine = match object.get("engine") {
        None | Some(Value::Null) => "lucene".to_string(),
        Some(Value::String(engine)) => engine.trim().to_ascii_lowercase(),
        Some(other) => return Err(type_error(&format!("{at}/engine"), "a string", other)),
    };
    let space_type = match object.get("space_type") {
        None | Some(Value::Null) => None,
        Some(Value::String(name)) => Some(space_type(field, pointer, name)?),
        Some(other) => return Err(type_error(&format!("{at}/space_type"), "a string", other)),
    };
    let parameters = match object.get("parameters") {
        None | Some(Value::Null) => BTreeMap::new(),
        Some(Value::Object(map)) => {
            let mut out = BTreeMap::new();
            for (key, value) in map {
                match key.as_str() {
                    "m" | "ef_construction" | "ef_search" => {
                        let positive = value.as_u64().unwrap_or(0);
                        let ceiling = if key == "m" { 512 } else { 65_536 };
                        if !(1..=ceiling).contains(&positive) {
                            return Err(SearchError::MappingParseError {
                                pointer: format!("{at}/parameters/{key}"),
                                detail: format!(
                                    "method parameter [{key}] on field [{field}] must be an \
                                     integer in [1, {ceiling}], got {value}"
                                ),
                            });
                        }
                        out.insert(key.clone(), value.clone());
                    }
                    "encoder" => {
                        if !value.is_string() {
                            return Err(type_error(
                                &format!("{at}/parameters/encoder"),
                                "a string",
                                value,
                            ));
                        }
                        out.insert(key.clone(), value.clone());
                    }
                    other => {
                        return Err(unsupported(
                            format!("{at}/parameters/{other}"),
                            format!(
                                "method parameter [{other}] on field [{field}] has no native \
                                 equivalent in this build"
                            ),
                        ))
                    }
                }
            }
            out
        }
        Some(other) => return Err(type_error(&format!("{at}/parameters"), "an object", other)),
    };
    for key in object.keys() {
        if !matches!(key.as_str(), "name" | "engine" | "space_type" | "parameters") {
            return Err(SearchError::MappingParseError {
                pointer: format!("{at}/{key}"),
                detail: format!("method parameter [{key}] on field [{field}] is not recognised"),
            });
        }
    }
    Ok(VectorMethod {
        name,
        engine,
        space_type,
        parameters,
    })
}

fn native_index(
    field: &str,
    pointer: &str,
    method: &VectorMethod,
) -> Result<IndexKind, SearchError> {
    match (method.name.as_str(), method.engine.as_str()) {
        ("hnsw", "lucene") | ("hnsw", "faiss") => {
            if !matches!(method.engine.as_str(), "lucene" | "faiss") {
                unreachable!()
            }
            Ok(IndexKind::Hnsw)
        }
        ("flat" | "brute_force" | "exact", "lucene" | "faiss" | "nmslib") => Ok(IndexKind::Plain),
        (name @ ("ivf" | "pq" | "disk" | "disk_ann" | "scann"), _) => Err(unsupported(
            format!("{pointer}/method/name"),
            format!(
                "method [{name}] on field [{field}] has no native index equivalent in this build"
            ),
        )),
        (name, engine) => Err(unsupported(
            format!("{pointer}/method"),
            format!(
                "method combination [{engine}/{name}] on field [{field}] has no native index \
                 equivalent in this build"
            ),
        )),
    }
}

fn space_type(field: &str, pointer: &str, name: &str) -> Result<SpaceType, SearchError> {
    SpaceType::parse(name).ok_or_else(|| {
        unsupported(
            format!("{pointer}/space_type"),
            format!(
                "space_type [{name}] on field [{field}] is not served; the supported space \
                 types are [l2, inner_product, cosine]"
            ),
        )
    })
}

fn unsupported(pointer: String, detail: String) -> SearchError {
    SearchError::MappingParseError {
        pointer,
        detail: format!("{detail}; see the capability matrix row {UNSUPPORTED_VECTOR_ROW}"),
    }
}

fn type_error(pointer: &str, expected: &str, found: &Value) -> SearchError {
    SearchError::MappingParseError {
        pointer: pointer.into(),
        detail: format!("expected {expected}, got {}", crate::mapping::parameters::json_kind(found)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mapping::mapper::FieldMapper;

    fn body(json: &str) -> Map<String, Value> {
        serde_json::from_str(json).unwrap()
    }

    fn spec(json: &str) -> Result<VectorFieldSpec, SearchError> {
        let body = body(json);
        VectorFieldSpec::from_mapping("embedding", "/properties/embedding", &body)
    }

    /// T129: both documented spellings parse into the same native index.
    #[test]
    fn dense_vector_and_knn_vector_map_to_the_native_index() {
        let dense = spec(r#"{"type": "dense_vector", "dims": 4, "similarity": "cosine"}"#).unwrap();
        assert_eq!(dense.dimension, 4);
        assert_eq!(dense.space_type, SpaceType::Cosine);
        assert_eq!(dense.index_kind, IndexKind::Hnsw);
        assert_eq!(dense.named_vector("embedding").metric, VectorMetric::Cosine);

        let knn = spec(
            r#"{"type": "knn_vector", "dimension": 8,
                "method": {"name": "hnsw", "engine": "faiss", "space_type": "inner_product",
                           "parameters": {"m": 16, "ef_construction": 128}}}"#,
        )
        .unwrap();
        assert_eq!(knn.dimension, 8);
        assert_eq!(knn.space_type, SpaceType::InnerProduct);
        assert_eq!(knn.index_kind, IndexKind::Hnsw);
        assert_eq!(knn.method.engine, "faiss");
        assert_eq!(knn.method.parameters["m"], Value::from(16));

        let flat = spec(r#"{"type": "dense_vector", "dims": 2, "index": true,
                            "method": {"name": "flat"}}"#)
        .unwrap();
        assert_eq!(flat.index_kind, IndexKind::Plain);
    }

    /// T129: a `dims`/`dimension` disagreement is refused naming the field.
    #[test]
    fn a_dims_mismatch_is_refused_naming_the_field() {
        let error = spec(r#"{"type": "knn_vector", "dimension": 4, "dims": 3}"#).unwrap_err();
        assert!(error.to_string().contains("embedding"), "{error}");
        assert!(error.to_string().contains("must agree"), "{error}");

        let error = spec(r#"{"type": "knn_vector", "dimension": 0}"#).unwrap_err();
        assert!(error.to_string().contains("embedding"), "{error}");

        let error = spec(r#"{"type": "knn_vector"}"#).unwrap_err();
        assert!(error.to_string().contains("requires a positive [dimension]"), "{error}");
    }

    /// T129: an unsupported space type or method is refused naming it and the row.
    #[test]
    fn unsupported_space_types_and_methods_are_refused_by_name() {
        let error =
            spec(r#"{"type": "knn_vector", "dimension": 3, "similarity": "l1"}"#).unwrap_err();
        assert!(error.to_string().contains("l1"), "{error}");
        assert!(error.to_string().contains(UNSUPPORTED_VECTOR_ROW), "{error}");

        let error = spec(
            r#"{"type": "knn_vector", "dimension": 3,
                "method": {"name": "ivf", "engine": "faiss"}}"#,
        )
        .unwrap_err();
        assert!(error.to_string().contains("ivf"), "{error}");

        let error = spec(r#"{"type": "knn_vector", "dimension": 3, "data_type": "binary"}"#)
            .unwrap_err();
        assert!(error.to_string().contains("binary"), "{error}");
    }

    /// T129: the mapping round-trips and `_field_caps` can report the method.
    #[test]
    fn the_spec_roundtrips_through_the_mapper() {
        let mapper = FieldMapper::parse(
            "embedding",
            &body(
                r#"{"type": "dense_vector", "dims": 3, "similarity": "l2",
                    "method": {"name": "hnsw", "engine": "lucene", "space_type": "l2",
                               "parameters": {"m": 8}}}"#,
            ),
        )
        .unwrap();
        let declared = mapper.vector.as_ref().expect("vector spec");
        assert_eq!(declared.dimension, 3);
        let json = mapper.to_json();
        assert_eq!(json["dimension"], 3);
        assert_eq!(json["method"]["name"], "hnsw");
        assert_eq!(json["method"]["space_type"], "l2");
        let reparsed = FieldMapper::parse("embedding", json.as_object().unwrap()).unwrap();
        assert_eq!(reparsed, mapper);
    }

    #[test]
    fn conflicting_similarity_and_method_space_type_are_refused() {
        let error = spec(
            r#"{"type": "knn_vector", "dimension": 3, "similarity": "cosine",
                "method": {"name": "hnsw", "space_type": "l2"}}"#,
        )
        .unwrap_err();
        assert!(error.to_string().contains("must agree"), "{error}");
    }
}
