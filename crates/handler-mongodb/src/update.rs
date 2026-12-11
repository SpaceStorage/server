//! Update operators and replacement documents (`contracts/operators.md`).
//!
//! The document is updated in memory and then written through
//! `ContainerCatalog::put`, which waits for the durable hook. This module never
//! evaluates a find filter: matching is the lowered `RelationalPlan` executed by
//! `document_scan`. `$pull` predicates reuse the same executor one value at a
//! time.
//!
//! Validation is a separate first pass ([`validate_update`]) so an unlisted
//! operator or modifier refuses the whole update before any document mutates.

use std::cmp::Ordering;

use bson::{Bson, Document};

use spacestorage_query::document_scan::{compare_bson, eval_predicate};
use spacestorage_query::relational::Expr;

use crate::error::MongoError;
use crate::lower;

/// The closed update operator list.
pub const CLOSED_UPDATE_OPERATORS: &[&str] = &[
    "$set", "$unset", "$inc", "$mul", "$min", "$max", "$rename", "$push", "$pull", "$pop",
    "$addToSet",
];

/// `$push` / `$addToSet` modifiers that are refused by name.
pub const REFUSED_MODIFIERS: &[&str] = &["$slice", "$position", "$sort"];

pub fn is_closed_update_operator(name: &str) -> bool {
    CLOSED_UPDATE_OPERATORS.contains(&name)
}

pub fn is_refused_modifier(name: &str) -> bool {
    REFUSED_MODIFIERS.contains(&name)
}

/// Whether `update` is a replacement document rather than an operator document.
pub fn is_replacement(update: &Document) -> bool {
    !update.keys().any(|key| key.starts_with('$'))
}

/// Refuse an update the closed operator table does not allow, before any
/// document is touched.
pub fn validate_update(update: &Document) -> Result<(), MongoError> {
    if is_replacement(update) {
        return Ok(());
    }
    for (operator, argument) in update {
        if !is_closed_update_operator(operator) {
            return Err(lower::refuse_operator(operator));
        }
        // A replacement key and an operator key in one document is a mix the
        // contract refuses as an operator document.
        if matches!(operator.as_str(), "$push" | "$addToSet") {
            if let Bson::Document(fields) = argument {
                for value in fields.values() {
                    // Only `$each` is an accepted modifier; every other
                    // `$`-prefixed key is refused by name.
                    if let Bson::Document(modifiers) = value {
                        for key in modifiers.keys() {
                            if key.starts_with('$') && key != "$each" {
                                return Err(lower::refuse_operator(key));
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// Apply one validated update to `doc`.
pub fn apply_update(doc: &mut Document, update: &Document) -> Result<(), MongoError> {
    if is_replacement(update) {
        let existing_id = doc.get("_id").cloned();
        if let (Some(new_id), Some(old_id)) = (update.get("_id"), existing_id.as_ref()) {
            if compare_bson(new_id, old_id) != Ordering::Equal {
                return Err(MongoError::new(
                    66,
                    "immutable_field:_id".to_string(),
                ));
            }
        }
        let mut replacement = update.clone();
        if !replacement.contains_key("_id") {
            if let Some(id) = existing_id {
                let mut with_id = Document::new();
                with_id.insert("_id", id);
                for (key, value) in replacement {
                    with_id.insert(key, value);
                }
                replacement = with_id;
            }
        }
        *doc = replacement;
        return Ok(());
    }
    for (operator, argument) in update {
        match operator.as_str() {
            "$set" => apply_set(doc, argument)?,
            "$unset" => apply_unset(doc, argument)?,
            "$inc" => apply_numeric(doc, argument, NumericOp::Add)?,
            "$mul" => apply_numeric(doc, argument, NumericOp::Mul)?,
            "$min" => apply_min_max(doc, argument, false)?,
            "$max" => apply_min_max(doc, argument, true)?,
            "$rename" => apply_rename(doc, argument)?,
            "$push" => apply_push(doc, argument, false)?,
            "$addToSet" => apply_push(doc, argument, true)?,
            "$pull" => apply_pull(doc, argument)?,
            "$pop" => apply_pop(doc, argument)?,
            other => return Err(lower::refuse_operator(other)),
        }
    }
    Ok(())
}

/// The equality predicates of `q`, used as the base of an inserting `upsert`.
pub fn upsert_base(filter: &Document) -> Document {
    let mut base = Document::new();
    for (field, value) in filter {
        if field.starts_with('$') {
            continue;
        }
        match value {
            Bson::Document(operators) if operators.keys().any(|k| k.starts_with('$')) => {
                if let Some(value) = operators.get("$eq") {
                    insert_path(&mut base, field, value.clone());
                }
            }
            other => insert_path(&mut base, field, other.clone()),
        }
    }
    base
}

fn apply_set(doc: &mut Document, argument: &Bson) -> Result<(), MongoError> {
    let Bson::Document(fields) = argument else {
        return Err(lower::refuse_operator("$set"));
    };
    for (path, value) in fields {
        insert_path(doc, path, value.clone());
    }
    Ok(())
}

fn apply_unset(doc: &mut Document, argument: &Bson) -> Result<(), MongoError> {
    let Bson::Document(fields) = argument else {
        return Err(lower::refuse_operator("$unset"));
    };
    for path in fields.keys() {
        remove_path(doc, path);
    }
    Ok(())
}

enum NumericOp {
    Add,
    Mul,
}

fn apply_numeric(doc: &mut Document, argument: &Bson, op: NumericOp) -> Result<(), MongoError> {
    let Bson::Document(fields) = argument else {
        return Err(lower::refuse_operator("$inc"));
    };
    for (path, delta) in fields {
        let current = get_path(doc, path).cloned();
        let value = match current {
            None => delta.clone(),
            Some(existing) => numeric_op(&existing, delta, &op).ok_or_else(|| {
                MongoError::new(2, format!("cannot_apply_numeric:{path}"))
            })?,
        };
        insert_path(doc, path, value);
    }
    Ok(())
}

fn numeric_op(stored: &Bson, delta: &Bson, op: &NumericOp) -> Option<Bson> {
    match (stored, delta) {
        (Bson::Int32(a), Bson::Int32(b)) => {
            let value = match op {
                NumericOp::Add => *a as i64 + *b as i64,
                NumericOp::Mul => *a as i64 * *b as i64,
            };
            Some(if i32::try_from(value).is_ok() {
                Bson::Int32(value as i32)
            } else {
                Bson::Int64(value)
            })
        }
        (Bson::Int32(a), Bson::Int64(b)) => Some(Bson::Int64(match op {
            NumericOp::Add => *a as i64 + *b,
            NumericOp::Mul => *a as i64 * *b,
        })),
        (Bson::Int64(a), Bson::Int32(b)) => Some(Bson::Int64(match op {
            NumericOp::Add => *a + *b as i64,
            NumericOp::Mul => *a * *b as i64,
        })),
        (Bson::Int64(a), Bson::Int64(b)) => Some(Bson::Int64(match op {
            NumericOp::Add => a + b,
            NumericOp::Mul => a * b,
        })),
        _ => {
            let a = number_of(stored)?;
            let b = number_of(delta)?;
            Some(Bson::Double(match op {
                NumericOp::Add => a + b,
                NumericOp::Mul => a * b,
            }))
        }
    }
}

fn number_of(value: &Bson) -> Option<f64> {
    match value {
        Bson::Int32(v) => Some(*v as f64),
        Bson::Int64(v) => Some(*v as f64),
        Bson::Double(v) => Some(*v),
        Bson::Decimal128(v) => v.to_string().parse().ok(),
        _ => None,
    }
}

fn apply_min_max(doc: &mut Document, argument: &Bson, keep_max: bool) -> Result<(), MongoError> {
    let operator = if keep_max { "$max" } else { "$min" };
    let Bson::Document(fields) = argument else {
        return Err(lower::refuse_operator(operator));
    };
    for (path, candidate) in fields {
        let replace = match get_path(doc, path) {
            None => true,
            Some(current) => {
                let cmp = compare_bson(candidate, current);
                if keep_max {
                    cmp == Ordering::Greater
                } else {
                    cmp == Ordering::Less
                }
            }
        };
        if replace {
            insert_path(doc, path, candidate.clone());
        }
    }
    Ok(())
}

fn apply_rename(doc: &mut Document, argument: &Bson) -> Result<(), MongoError> {
    let Bson::Document(fields) = argument else {
        return Err(lower::refuse_operator("$rename"));
    };
    for (from, to) in fields {
        let Bson::String(to) = to else {
            return Err(lower::refuse_operator("$rename"));
        };
        if let Some(value) = remove_path_value(doc, from) {
            insert_path(doc, to, value);
        }
    }
    Ok(())
}

fn apply_push(doc: &mut Document, argument: &Bson, set_semantics: bool) -> Result<(), MongoError> {
    let operator = if set_semantics { "$addToSet" } else { "$push" };
    let Bson::Document(fields) = argument else {
        return Err(lower::refuse_operator(operator));
    };
    for (path, value) in fields {
        let values: Vec<Bson> = match value {
            Bson::Document(modifiers) if modifiers.contains_key("$each") => {
                for key in modifiers.keys() {
                    if is_refused_modifier(key) {
                        return Err(lower::refuse_operator(key));
                    }
                    if key != "$each" {
                        return Err(lower::refuse_operator(key));
                    }
                }
                match modifiers.get("$each") {
                    Some(Bson::Array(items)) => items.clone(),
                    _ => return Err(lower::refuse_operator(operator)),
                }
            }
            other => vec![other.clone()],
        };
        let mut array = match get_path(doc, path).cloned() {
            None => Vec::new(),
            Some(Bson::Array(items)) => items,
            Some(_) => return Err(MongoError::new(2, format!("not_an_array:{path}"))),
        };
        for value in values {
            if set_semantics
                && array
                    .iter()
                    .any(|existing| compare_bson(existing, &value) == Ordering::Equal)
            {
                continue;
            }
            array.push(value);
        }
        insert_path(doc, path, Bson::Array(array));
    }
    Ok(())
}

fn apply_pull(doc: &mut Document, argument: &Bson) -> Result<(), MongoError> {
    let Bson::Document(fields) = argument else {
        return Err(lower::refuse_operator("$pull"));
    };
    for (path, condition) in fields {
        let Some(Bson::Array(items)) = get_path(doc, path).cloned() else {
            continue;
        };
        let predicate = pull_predicate(condition)?;
        let kept: Vec<Bson> = items
            .into_iter()
            .filter(|item| {
                let candidate = bson_doc_with("v", item.clone());
                !predicate
                    .as_ref()
                    .map(|expr| eval_predicate(expr, &candidate).unwrap_or(false))
                    .unwrap_or(false)
            })
            .collect();
        insert_path(doc, path, Bson::Array(kept));
    }
    Ok(())
}

fn pull_predicate(condition: &Bson) -> Result<Option<Expr>, MongoError> {
    match condition {
        Bson::Document(operators) if operators.keys().any(|key| key.starts_with('$')) => {
            let wrapper = bson_doc_with("v", condition.clone());
            lower::lower_filter(&wrapper).map(Some)
        }
        other => {
            // Plain equality: `{v: value}`.
            let wrapper = bson_doc_with("v", other.clone());
            lower::lower_filter(&wrapper).map(Some)
        }
    }
}

fn apply_pop(doc: &mut Document, argument: &Bson) -> Result<(), MongoError> {
    let Bson::Document(fields) = argument else {
        return Err(lower::refuse_operator("$pop"));
    };
    for (path, direction) in fields {
        let Some(Bson::Array(mut items)) = get_path(doc, path).cloned() else {
            continue;
        };
        let first = matches!(direction, Bson::Int32(-1) | Bson::Int64(-1));
        if !items.is_empty() {
            if first {
                items.remove(0);
            } else {
                items.pop();
            }
        }
        insert_path(doc, path, Bson::Array(items));
    }
    Ok(())
}

fn bson_doc_with(field: &str, value: Bson) -> Document {
    let mut doc = Document::new();
    doc.insert(field, value);
    doc
}

// ---------------------------------------------------------------------------
// Dotted-path get / insert / remove
// ---------------------------------------------------------------------------

fn path_segments(path: &str) -> Vec<&str> {
    path.split('.').collect()
}

fn get_path<'a>(doc: &'a Document, path: &str) -> Option<&'a Bson> {
    let segments = path_segments(path);
    get_segments(doc, &segments)
}

fn get_segments<'a>(doc: &'a Document, segments: &[&str]) -> Option<&'a Bson> {
    let Some((first, rest)) = segments.split_first() else {
        return None;
    };
    let value = doc.get(*first)?;
    if rest.is_empty() {
        return Some(value);
    }
    match value {
        Bson::Document(inner) => get_segments(inner, rest),
        Bson::Array(items) => {
            let index: usize = rest[0].parse().ok()?;
            let item = items.get(index)?;
            if rest.len() == 1 {
                Some(item)
            } else {
                match item {
                    Bson::Document(inner) => get_segments(inner, &rest[1..]),
                    _ => None,
                }
            }
        }
        _ => None,
    }
}

fn insert_path(doc: &mut Document, path: &str, value: Bson) {
    let segments = path_segments(path);
    insert_segments(doc, &segments, value);
}

fn insert_segments(doc: &mut Document, segments: &[&str], value: Bson) {
    let Some((first, rest)) = segments.split_first() else {
        return;
    };
    if rest.is_empty() {
        doc.insert(*first, value);
        return;
    }
    match doc.get_mut(*first) {
        Some(Bson::Document(inner)) => insert_segments(inner, rest, value),
        Some(Bson::Array(items)) => {
            if let Ok(index) = rest[0].parse::<usize>() {
                if rest.len() == 1 {
                    if index < items.len() {
                        items[index] = value;
                    } else {
                        items.push(value);
                    }
                } else if let Some(Bson::Document(inner)) = items.get_mut(index) {
                    insert_segments(inner, &rest[1..], value);
                }
            }
        }
        _ => {
            let mut inner = Document::new();
            insert_segments(&mut inner, rest, value);
            doc.insert(*first, Bson::Document(inner));
        }
    }
}

fn remove_path(doc: &mut Document, path: &str) {
    let segments = path_segments(path);
    remove_segments(doc, &segments);
}

fn remove_segments(doc: &mut Document, segments: &[&str]) {
    let Some((first, rest)) = segments.split_first() else {
        return;
    };
    if rest.is_empty() {
        doc.remove(*first);
        return;
    }
    match doc.get_mut(*first) {
        Some(Bson::Document(inner)) => remove_segments(inner, rest),
        Some(Bson::Array(items)) => {
            if let Ok(index) = rest[0].parse::<usize>() {
                if rest.len() == 1 {
                    if index < items.len() {
                        items.remove(index);
                    }
                } else if let Some(Bson::Document(inner)) = items.get_mut(index) {
                    remove_segments(inner, &rest[1..]);
                }
            }
        }
        _ => {}
    }
}

fn remove_path_value(doc: &mut Document, path: &str) -> Option<Bson> {
    let segments = path_segments(path);
    remove_segments_value(doc, &segments)
}

fn remove_segments_value(doc: &mut Document, segments: &[&str]) -> Option<Bson> {
    let (first, rest) = segments.split_first()?;
    if rest.is_empty() {
        return doc.remove(*first);
    }
    match doc.get_mut(*first) {
        Some(Bson::Document(inner)) => remove_segments_value(inner, rest),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    #[test]
    fn operator_lists_are_closed() {
        assert!(is_closed_update_operator("$set"));
        assert!(!is_closed_update_operator("$currentDate"));
        assert!(is_refused_modifier("$slice"));
        assert!(!is_refused_modifier("$each"));
    }

    #[test]
    fn set_unset_and_inc_follow_dotted_paths() {
        let mut doc = doc! {"_id": 1, "a": {"b": 2}};
        let update = doc! {"$set": {"a.c": 3, "d": 4}, "$inc": {"a.b": 1}};
        validate_update(&update).unwrap();
        apply_update(&mut doc, &update).unwrap();
        let nested = doc.get_document("a").unwrap();
        assert_eq!(nested.get_i32("b").unwrap(), 3);
        assert_eq!(nested.get_i32("c").unwrap(), 3);
        assert_eq!(doc.get_i32("d").unwrap(), 4);
    }

    #[test]
    fn replacement_keeps_the_stored_id() {
        let mut doc = doc! {"_id": "k", "a": 1};
        let update = doc! {"b": 2};
        apply_update(&mut doc, &update).unwrap();
        assert_eq!(doc.get_str("_id").unwrap(), "k");
        assert!(doc.get_i32("b").is_ok());
        assert!(doc.get_i32("a").is_err());
    }

    #[test]
    fn array_operators_are_closed_and_ordered() {
        let mut doc = doc! {"_id": 1, "a": [1, 2]};
        apply_update(&mut doc, &doc! {"$push": {"a": {"$each": [3, 4]}}}).unwrap();
        apply_update(&mut doc, &doc! {"$push": {"a": 4}}).unwrap();
        apply_update(&mut doc, &doc! {"$addToSet": {"a": 4}}).unwrap();
        apply_update(&mut doc, &doc! {"$pop": {"a": -1}}).unwrap();
        apply_update(&mut doc, &doc! {"$pull": {"a": {"$gt": 2}}}).unwrap();
        assert_eq!(doc.get_array("a").unwrap(), &vec![Bson::Int32(2)]);
        assert!(validate_update(&doc! {"$push": {"a": {"$slice": 1}}}).is_err());
        assert!(validate_update(&doc! {"$currentDate": {"a": true}}).is_err());
    }

    #[test]
    fn min_max_and_rename_use_bson_order() {
        let mut doc = doc! {"_id": 1, "a": 5, "b": "x"};
        apply_update(&mut doc, &doc! {"$min": {"a": 3}, "$max": {"b": "y"}}).unwrap();
        apply_update(&mut doc, &doc! {"$rename": {"a": "c"}}).unwrap();
        assert_eq!(doc.get_i32("c").unwrap(), 3);
        assert_eq!(doc.get_str("b").unwrap(), "y");
        assert!(doc.get("a").is_none());
    }
}
