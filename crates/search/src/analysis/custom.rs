//! Custom analysis from index settings (`T076`, `FR-OS-506`/`FR-OS-507`;
//! `contracts/analysis-v1.md` §2).
//!
//! `[settings.analysis]` declares named `char_filter`, `tokenizer`, `filter`,
//! `analyzer` and `normalizer` components. Declarations are validated in order
//! (components before the analyzers that reference them), an unknown reference
//! is refused by name, and a synonym file is read during create so a missing
//! path is a refusal rather than a silently empty set.
//!
//! The returned [`ParsedAnalysis::settings`] is the **expanded** analysis
//! object: a file synonym set is stored inline, so a restart rebuilds the same
//! registry without touching the filesystem (`FR-OS-510`).

use std::path::Path;

use serde_json::{Map, Value};

use crate::analysis::registry::AnalyzerRegistry;
use crate::error::SearchError;
use crate::store::blocking;

/// A registry plus the analysis settings body to persist with the index.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedAnalysis {
    pub registry: AnalyzerRegistry,
    /// The expanded `[analysis]` object (file synonyms inlined).
    pub settings: Value,
}

/// Parse `[settings.analysis]`, reading synonym files relative to `base`.
///
/// Returns `None` when the settings declare no analysis section.
pub fn parse_analysis_settings(
    settings: &Value,
    base: &Path,
) -> Result<Option<ParsedAnalysis>, SearchError> {
    let Some(analysis) = analysis_section(settings) else {
        return Ok(None);
    };
    let object = analysis.as_object().ok_or_else(|| {
        SearchError::InvalidAnalysisParameter {
            component: "analysis".into(),
            detail: "[settings.analysis] must be an object".into(),
        }
    })?;

    let mut registry = AnalyzerRegistry::with_builtins();
    let mut expanded = Map::new();

    // Declarations are processed in dependency order: components first, then
    // the analyzers and normalizers that reference them. `serde_json`'s map is
    // ordered, so iterating the object directly would let an `analyzer` run
    // before the `filter` it names.
    for section in ["char_filter", "tokenizer", "filter", "analyzer", "normalizer"] {
        let Some(body) = object.get(section) else {
            continue;
        };
        match section {
            "char_filter" => {
                let declarations = declarations(section, body)?;
                let mut out = Map::new();
                for (name, body) in &declarations {
                    registry.define_char_filter(name, body)?;
                    out.insert(name.clone(), body.clone());
                }
                expanded.insert(section.to_owned(), Value::Object(out));
            }
            "tokenizer" => {
                let declarations = declarations(section, body)?;
                let mut out = Map::new();
                for (name, body) in &declarations {
                    registry.define_tokenizer(name, body)?;
                    out.insert(name.clone(), body.clone());
                }
                expanded.insert(section.to_owned(), Value::Object(out));
            }
            "filter" => {
                let declarations = declarations(section, body)?;
                let mut out = Map::new();
                for (name, body) in &declarations {
                    let body = expand_synonyms(name, body, base)?;
                    registry.define_filter(name, &body)?;
                    out.insert(name.clone(), body);
                }
                expanded.insert(section.to_owned(), Value::Object(out));
            }
            "analyzer" => {
                let declarations = declarations(section, body)?;
                let mut out = Map::new();
                for (name, body) in &declarations {
                    define_analyzer(&mut registry, name, body)?;
                    out.insert(name.clone(), body.clone());
                }
                expanded.insert(section.to_owned(), Value::Object(out));
            }
            "normalizer" => {
                let declarations = declarations(section, body)?;
                let mut out = Map::new();
                for (name, body) in &declarations {
                    registry.define_custom_normalizer(name, body)?;
                    out.insert(name.clone(), body.clone());
                }
                expanded.insert(section.to_owned(), Value::Object(out));
            }
            _ => unreachable!("checked section list"),
        }
    }

    // Any other section is refused rather than ignored.
    for section in object.keys() {
        if !matches!(
            section.as_str(),
            "char_filter" | "tokenizer" | "filter" | "analyzer" | "normalizer"
        ) {
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "[settings.analysis.{section}] is not implemented in this build; refusing \
                     instead of ignoring it"
                ),
            });
        }
    }

    Ok(Some(ParsedAnalysis {
        registry,
        settings: Value::Object(expanded),
    }))
}

fn analysis_section(settings: &Value) -> Option<&Value> {
    let object = settings.as_object()?;
    object.get("analysis").or_else(|| {
        object
            .get("index")
            .and_then(Value::as_object)
            .and_then(|index| index.get("analysis"))
    })
}

fn declarations(section: &str, body: &Value) -> Result<Vec<(String, Value)>, SearchError> {
    let object = body.as_object().ok_or_else(|| SearchError::InvalidAnalysisParameter {
        component: section.to_owned(),
        detail: format!("[settings.analysis.{section}] must be an object"),
    })?;
    Ok(object
        .iter()
        .map(|(name, body)| (name.clone(), body.clone()))
        .collect())
}

/// A custom analyzer may name its `type`; a bare built-in type is an alias.
fn define_analyzer(
    registry: &mut AnalyzerRegistry,
    name: &str,
    body: &Value,
) -> Result<(), SearchError> {
    let object = body.as_object().ok_or_else(|| SearchError::InvalidAnalysisParameter {
        component: "analyzer".into(),
        detail: format!("analyzer [{name}] must be an object"),
    })?;
    let is_alias = object
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|ty| ty != "custom")
        && !object.contains_key("tokenizer")
        && !object.contains_key("filter")
        && !object.contains_key("char_filter");
    if is_alias {
        let target = object
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        registry.define_custom(name, &serde_json::json!({ "analyzer": target }))
    } else {
        registry.define_custom(name, body)
    }
}

/// Inline `synonyms_path` so the persisted settings rebuild without file IO.
fn expand_synonyms(name: &str, body: &Value, base: &Path) -> Result<Value, SearchError> {
    let mut object = body
        .as_object()
        .cloned()
        .ok_or_else(|| SearchError::InvalidAnalysisParameter {
            component: "filter".into(),
            detail: format!("filter [{name}] must be an object"),
        })?;
    let ty = object
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if !matches!(ty.as_str(), "synonym" | "synonym_graph") {
        return Ok(Value::Object(object));
    }
    let Some(path) = object.get("synonyms_path").and_then(Value::as_str) else {
        return Ok(Value::Object(object));
    };
    if object.contains_key("synonyms") {
        return Err(SearchError::InvalidAnalysisParameter {
            component: "synonym".into(),
            detail: format!(
                "filter [{name}] declares both `synonyms` and `synonyms_path`; name one"
            ),
        });
    }
    let resolved = if Path::new(path).is_absolute() {
        Path::new(path).to_path_buf()
    } else {
        base.join(path)
    };
    let bytes = blocking::read_file("analysis_synonyms_read", &resolved).map_err(|error| {
        SearchError::InvalidAnalysisParameter {
            component: "synonym".into(),
            detail: format!(
                "synonym file [{}] could not be read: {error}",
                resolved.display()
            ),
        }
    })?;
    let text = String::from_utf8(bytes).map_err(|error| {
        SearchError::InvalidAnalysisParameter {
            component: "synonym".into(),
            detail: format!("synonym file [{}] is not UTF-8: {error}", resolved.display()),
        }
    })?;
    let lines: Vec<Value> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| Value::String(line.to_owned()))
        .collect();
    object.remove("synonyms_path");
    object.insert("synonyms".into(), Value::Array(lines));
    Ok(Value::Object(object))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn terms(registry: &AnalyzerRegistry, name: &str, text: &str) -> Vec<String> {
        registry
            .analyze(name, text)
            .unwrap()
            .into_iter()
            .map(|token| token.term)
            .collect()
    }

    /// T076: a named tokenizer/filter/analyzer set is declared and usable.
    #[test]
    fn settings_declare_and_wire_components() {
        let settings = json!({
            "analysis": {
                "tokenizer": {
                    "my_pattern": {"type": "pattern", "pattern": "[-]+"}
                },
                "filter": {
                    "my_fold": {"type": "asciifolding"}
                },
                "analyzer": {
                    "my_analyzer": {
                        "type": "custom",
                        "tokenizer": "my_pattern",
                        "filter": ["lowercase", "my_fold"]
                    }
                }
            }
        });
        let parsed = parse_analysis_settings(&settings, Path::new("."))
            .unwrap()
            .expect("analysis present");
        assert_eq!(
            terms(&parsed.registry, "my_analyzer", "Café-42"),
            ["cafe", "42"]
        );
        // The expanded settings keep the declarations for `_settings`.
        assert!(parsed.settings.get("analyzer").is_some());
    }

    /// T076: an unknown component reference is refused by name.
    #[test]
    fn unknown_component_reference_is_refused() {
        let settings = json!({
            "analysis": {
                "analyzer": {
                    "bad": {"type": "custom", "tokenizer": "nope"}
                }
            }
        });
        let error = parse_analysis_settings(&settings, Path::new(".")).unwrap_err();
        assert!(matches!(
            error,
            SearchError::UnknownAnalysisComponent { kind: "tokenizer", ref name } if name == "nope"
        ));
    }

    /// T076: a missing synonym file is refused naming its path (no fallback).
    #[test]
    fn missing_synonym_file_is_refused_naming_the_path() {
        let settings = json!({
            "analysis": {
                "filter": {
                    "syn": {"type": "synonym_graph", "synonyms_path": "does-not-exist.txt"}
                },
                "analyzer": {
                    "custom_syn": {"type": "custom", "tokenizer": "standard", "filter": ["lowercase", "syn"]}
                }
            }
        });
        let error = parse_analysis_settings(&settings, Path::new("/nonexistent-base"))
            .unwrap_err();
        let text = error.to_string();
        assert!(text.contains("does-not-exist.txt"), "{text}");
    }

    /// T076: an inline synonym file is expanded into the persisted settings.
    #[test]
    fn synonym_file_is_inlined_for_restart() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("synonyms.txt"),
            "# comment\nquick => fast, rapid\n",
        )
        .unwrap();
        let settings = json!({
            "index": {
                "analysis": {
                    "filter": {
                        "syn": {"type": "synonym_graph", "synonyms_path": "synonyms.txt"}
                    },
                    "analyzer": {
                        "syn_analyzer": {
                            "type": "custom",
                            "tokenizer": "standard",
                            "filter": ["lowercase", "syn"]
                        }
                    }
                }
            }
        });
        let parsed = parse_analysis_settings(&settings, dir.path())
            .unwrap()
            .expect("analysis present");
        assert_eq!(
            terms(&parsed.registry, "syn_analyzer", "quick"),
            ["fast", "rapid"]
        );
        let syn = parsed
            .settings
            .get("filter")
            .and_then(|filter| filter.get("syn"))
            .expect("filter kept");
        assert!(syn.get("synonyms").is_some());
        assert!(syn.get("synonyms_path").is_none());
    }

    /// T076: a bare built-in `type` declares an alias.
    #[test]
    fn builtin_type_declares_an_alias() {
        let settings = json!({
            "analysis": {
                "analyzer": {"my_standard": {"type": "standard"}}
            }
        });
        let parsed = parse_analysis_settings(&settings, Path::new("."))
            .unwrap()
            .expect("analysis present");
        assert_eq!(terms(&parsed.registry, "my_standard", "Hello"), ["hello"]);
    }

    /// T076: an unknown analysis section is refused instead of ignored.
    #[test]
    fn unknown_section_is_refused() {
        let settings = json!({"analysis": {"nope": {}}});
        let error = parse_analysis_settings(&settings, Path::new(".")).unwrap_err();
        assert!(error.to_string().contains("analysis.nope"), "{error}");
    }
}
