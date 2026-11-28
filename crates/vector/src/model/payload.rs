//! Payload model + nested-path helpers (020 T034/T056).

use serde_json::Value;

/// The set of top-level payload keys of a point, in sorted order (used by
/// `facet`/`scroll` projections).
pub fn top_level_keys(payload: &Value) -> Vec<String> {
    match payload {
        Value::Object(map) => map.keys().cloned().collect(),
        _ => Vec::new(),
    }
}

/// Resolve a dotted nested path (`a.b.c`) into a payload value (FR-065).
pub fn resolve_path<'a>(payload: &'a Value, path: &str) -> Option<&'a Value> {
    let mut current = payload;
    for segment in path.split('.') {
        current = current.get(segment)?;
    }
    Some(current)
}

/// A payload mutation (FR-065). Every op advances the point version.
#[derive(Debug, Clone, PartialEq)]
pub enum PayloadOp {
    /// `set` — set/add fields; keys may be dotted nested paths.
    Set(Value),
    /// `delete` — delete nested paths.
    Delete(Vec<String>),
    /// `overwrite` — replace the whole payload.
    Overwrite(Value),
    /// `clear` — remove the payload entirely.
    Clear,
}

impl PayloadOp {
    /// `set` with an object of `path → value` entries.
    pub fn set(object: Value) -> Self {
        Self::Set(object)
    }

    /// `delete` of a list of nested paths.
    pub fn delete(paths: Vec<&str>) -> Self {
        Self::Delete(paths.into_iter().map(str::to_string).collect())
    }

    /// `overwrite` of the whole payload.
    pub fn overwrite(value: Value) -> Self {
        Self::Overwrite(value)
    }

    /// `clear` of the payload.
    pub fn clear() -> Self {
        Self::Clear
    }
}

/// Apply a `set` mutation: each dotted key creates intermediate objects.
pub fn set_field(payload: &mut Value, path: &str, value: Value) {
    let segments: Vec<&str> = path.split('.').collect();
    set_segments(payload, &segments, value);
}

fn set_segments(current: &mut Value, segments: &[&str], value: Value) {
    let Some((head, rest)) = segments.split_first() else {
        *current = value;
        return;
    };
    if !current.is_object() {
        *current = Value::Object(serde_json::Map::new());
    }
    let map = current.as_object_mut().expect("object");
    let child = map
        .entry(head.to_string())
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    set_segments(child, rest, value);
}

/// Apply a `delete` mutation over a dotted path.
pub fn delete_field(payload: &mut Value, path: &str) {
    let segments: Vec<&str> = path.split('.').collect();
    delete_segments(payload, &segments);
}

fn delete_segments(current: &mut Value, segments: &[&str]) {
    let Some((head, rest)) = segments.split_first() else {
        return;
    };
    let Value::Object(map) = current else {
        return;
    };
    if rest.is_empty() {
        map.remove(*head);
        return;
    }
    if let Some(child) = map.get_mut(*head) {
        delete_segments(child, rest);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_a_dotted_nested_path() {
        let p = serde_json::json!({"a": {"b": {"c": 7}}});
        assert_eq!(resolve_path(&p, "a.b.c"), Some(&serde_json::json!(7)));
        assert_eq!(resolve_path(&p, "a.x"), None);
        assert_eq!(top_level_keys(&p), vec!["a".to_string()]);
    }

    #[test]
    fn set_and_delete_create_and_remove_nested_paths() {
        let mut p = serde_json::json!({});
        set_field(&mut p, "a.b.c", serde_json::json!(1));
        set_field(&mut p, "a.b.d", serde_json::json!(2));
        assert_eq!(p, serde_json::json!({"a": {"b": {"c": 1, "d": 2}}}));
        delete_field(&mut p, "a.b.c");
        assert_eq!(p, serde_json::json!({"a": {"b": {"d": 2}}}));
        delete_field(&mut p, "a");
        assert_eq!(p, serde_json::json!({}));
    }
}
