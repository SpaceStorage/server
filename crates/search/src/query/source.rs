//! `_source` filtering on read (`T049`; `FR-OS-313`).
//!
//! The stored bytes are never rewritten or reconstructed field-by-field. A
//! filter walks the decoded JSON, keeps the included paths (wildcards and
//! dotted nested paths included) and drops the excluded ones.

use serde_json::{Map, Value};

use super::ast::SourceFilter;

/// Apply an include/exclude filter to one stored `_source` value.
pub fn filter_source(value: &Value, filter: &SourceFilter) -> Value {
    if !filter.enabled {
        return Value::Null;
    }
    let mut out = if filter.includes.is_empty() {
        value.clone()
    } else {
        let mut merged = Value::Object(Map::new());
        for pattern in &filter.includes {
            if let Some(part) = extract(value, &pattern.split('.').collect::<Vec<_>>()) {
                merged = merge(merged, part);
            }
        }
        merged
    };
    for pattern in &filter.excludes {
        remove(&mut out, &pattern.split('.').collect::<Vec<_>>());
    }
    out
}

fn extract(value: &Value, segments: &[&str]) -> Option<Value> {
    let Some((head, rest)) = segments.split_first() else {
        return Some(value.clone());
    };
    match value {
        Value::Object(map) => {
            if *head == "*" {
                let mut out = Map::new();
                for (key, child) in map {
                    if let Some(part) = extract(child, rest) {
                        out.insert(key.clone(), part);
                    }
                }
                if out.is_empty() {
                    None
                } else {
                    Some(Value::Object(out))
                }
            } else {
                let child = map.get(*head)?;
                let extracted = extract(child, rest)?;
                let mut out = Map::new();
                out.insert((*head).to_string(), extracted);
                Some(Value::Object(out))
            }
        }
        Value::Array(items) => {
            // A `*` segment matches array elements implicitly, so it is
            // consumed when traversing an array.
            let child_segments = if *head == "*" { rest } else { segments };
            let extracted: Vec<Value> = items
                .iter()
                .filter_map(|item| extract(item, child_segments))
                .collect();
            if extracted.is_empty() {
                None
            } else {
                Some(Value::Array(extracted))
            }
        }
        _ => None,
    }
}

fn remove(value: &mut Value, segments: &[&str]) {
    let Some((head, rest)) = segments.split_first() else {
        return;
    };
    match value {
        Value::Object(map) => {
            if *head == "*" {
                if rest.is_empty() {
                    map.clear();
                } else {
                    for child in map.values_mut() {
                        remove(child, rest);
                    }
                }
            } else if rest.is_empty() {
                map.remove(*head);
            } else if let Some(child) = map.get_mut(*head) {
                remove(child, rest);
            }
        }
        Value::Array(items) => {
            for item in items {
                remove(item, segments);
            }
        }
        _ => {}
    }
}

fn merge(left: Value, right: Value) -> Value {
    match (left, right) {
        (Value::Object(mut left), Value::Object(right)) => {
            for (key, value) in right {
                let merged = match left.remove(&key) {
                    Some(existing) => merge(existing, value),
                    None => value,
                };
                left.insert(key, merged);
            }
            Value::Object(left)
        }
        (Value::Array(mut left), Value::Array(right)) => {
            left.extend(right);
            Value::Array(left)
        }
        (_, right) => right,
    }
}

/// True when `pattern` (with `*` wildcards) matches `text`.
pub fn wildcard_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    fn walk(pattern: &[char], text: &[char]) -> bool {
        match pattern.split_first() {
            None => text.is_empty(),
            Some(('*', rest)) => {
                (0..=text.len()).any(|skip| walk(rest, &text[skip..]))
            }
            Some((head, rest)) => text
                .split_first()
                .is_some_and(|(first, tail)| first == head && walk(rest, tail)),
        }
    }
    walk(&pattern, &text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn includes_and_excludes_keep_nested_paths() {
        let source = json!({
            "title": "a",
            "author": {"name": "n", "secret": "s"},
            "tags": ["x", "y"]
        });
        let filter = SourceFilter {
            enabled: true,
            includes: vec!["title".into(), "author.*".into()],
            excludes: vec!["author.secret".into()],
        };
        assert_eq!(
            filter_source(&source, &filter),
            json!({"title": "a", "author": {"name": "n"}})
        );
    }

    #[test]
    fn wildcards_and_arrays_are_supported() {
        let source = json!({"items": [{"k": 1, "v": 2}, {"k": 3, "v": 4}]});
        let filter = SourceFilter {
            enabled: true,
            includes: vec!["items.*.k".into()],
            excludes: Vec::new(),
        };
        assert_eq!(
            filter_source(&source, &filter),
            json!({"items": [{"k": 1}, {"k": 3}]})
        );
    }

    #[test]
    fn disabled_source_returns_null_and_missing_paths_are_ignored() {
        assert_eq!(
            filter_source(&json!({"a": 1}), &SourceFilter::disabled()),
            Value::Null
        );
        let filter = SourceFilter {
            enabled: true,
            includes: vec!["absent".into()],
            excludes: Vec::new(),
        };
        assert_eq!(filter_source(&json!({"a": 1}), &filter), json!({}));
    }

    #[test]
    fn wildcard_match_is_a_glob() {
        assert!(wildcard_match("auth*", "author"));
        assert!(wildcard_match("*", "anything"));
        assert!(wildcard_match("auth*r", "author"));
        assert!(!wildcard_match("auth*r", "authors"));
        assert!(wildcard_match("a*b*c", "axxbyyc"));
    }
}
