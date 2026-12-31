//! Document executor for `document_store` plans (`026` T048a, T051).
//!
//! `PlannerEngine` dispatches here when **every** `Scan` source in the plan is a
//! `document_store` container, and the MongoDB handler never evaluates a
//! predicate itself (plan.md Query, research R5). The executor:
//!
//! - reads the catalog rows for a scan (key → BSON document),
//! - evaluates the whole `RelationalPlan` node tree: `Filter` (including the
//!   `mdb_*` calls, `InList`, and `Unary(Not)`), `Project`, `Sort`, `Limit`,
//!   `Aggregate`, `Join`, and `ArrayJoin`,
//! - compares values with the MongoDB BSON precedence of research R8 / data-model
//!   §8, not with the columnar comparator.
//!
//! Rows are `bson::Document`; no columnar encoding is involved, and the code
//! never calls `ColumnarOps`.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, VecDeque};

use bson::raw::{RawBsonRef, RawDocument};
use bson::{Bson, Document};
use spacestorage_types::{ContainerCatalog, ContainerId, L3Model};

use crate::capability::ColumnarResult;
use crate::catalog_exec::SharedCatalog;
use crate::error::ExecError;
use crate::relational::{
    AggregateNode, ArrayJoinNode, Expr, FilterNode, JoinNode, LimitNode, LiteralValue, ProjectNode,
    Projection, RelationalNode, RelationalPlan, ScanNode, SortNode, UnaryOp, BinaryOp,
};

// ---------------------------------------------------------------------------
// BSON comparison (T051, research R8 / data-model §8)
// ---------------------------------------------------------------------------

/// MongoDB type-precedence class of a BSON value. Numbers of every type share
/// one class; strings and symbols share one; the rest are distinct.
pub fn bson_class(value: &Bson) -> u8 {
    match value {
        Bson::MinKey => 1,
        Bson::Null | Bson::Undefined => 2,
        Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_) => 3,
        Bson::String(_) | Bson::Symbol(_) => 4,
        Bson::Document(_) => 5,
        Bson::Array(_) => 6,
        Bson::Binary(_) => 7,
        Bson::ObjectId(_) | Bson::DbPointer(_) => 8,
        Bson::Boolean(_) => 9,
        Bson::DateTime(_) => 10,
        Bson::Timestamp(_) => 11,
        Bson::RegularExpression(_) => 12,
        Bson::JavaScriptCode(_) => 13,
        Bson::JavaScriptCodeWithScope(_) => 14,
        Bson::MaxKey => 15,
    }
}

enum Number {
    Int(i128),
    Float(f64),
}

fn as_number(value: &Bson) -> Option<Number> {
    match value {
        Bson::Int32(v) => Some(Number::Int(*v as i128)),
        Bson::Int64(v) => Some(Number::Int(*v as i128)),
        Bson::Double(v) => Some(Number::Float(*v)),
        Bson::Decimal128(v) => Some(Number::Float(v.to_string().parse().unwrap_or(f64::NAN))),
        _ => None,
    }
}

fn cmp_numbers(a: &Number, b: &Number) -> Ordering {
    // MongoDB: NaN equals NaN and sorts before every other number.
    fn cmp_float(a: f64, b: f64) -> Ordering {
        match (a.is_nan(), b.is_nan()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => a.partial_cmp(&b).unwrap_or(Ordering::Equal),
        }
    }
    match (a, b) {
        (Number::Int(x), Number::Int(y)) => x.cmp(y),
        (Number::Float(x), Number::Float(y)) => cmp_float(*x, *y),
        (Number::Int(x), Number::Float(y)) => cmp_float(*x as f64, *y),
        (Number::Float(x), Number::Int(y)) => cmp_float(*x, *y as f64),
    }
}

/// MongoDB comparison of two BSON values (research R8, data-model §8).
///
/// Numbers compare numerically across types (`1` equals `1.0`), NaN equals NaN
/// and sorts first, and two values of different classes order by the class, not
/// by their payload.
pub fn compare_bson(a: &Bson, b: &Bson) -> Ordering {
    let (ca, cb) = (bson_class(a), bson_class(b));
    if ca != cb {
        return ca.cmp(&cb);
    }
    match (a, b) {
        (Bson::MinKey, _) | (Bson::MaxKey, _) | (Bson::Null, _) | (Bson::Undefined, _) => {
            Ordering::Equal
        }
        _ if ca == 3 => cmp_numbers(
            &as_number(a).unwrap_or(Number::Int(0)),
            &as_number(b).unwrap_or(Number::Int(0)),
        ),
        (Bson::String(x), Bson::String(y)) => x.cmp(y),
        (Bson::Symbol(x), Bson::Symbol(y)) => x.cmp(y),
        (Bson::Symbol(x), Bson::String(y)) | (Bson::String(x), Bson::Symbol(y)) => x.cmp(y),
        (Bson::Document(x), Bson::Document(y)) => cmp_documents(x, y),
        (Bson::Array(x), Bson::Array(y)) => cmp_arrays(x, y),
        (Bson::Binary(x), Bson::Binary(y)) => {
            cmp_binary_subtype(&x.subtype, &y.subtype).then_with(|| x.bytes.cmp(&y.bytes))
        }
        (Bson::ObjectId(x), Bson::ObjectId(y)) => x.bytes().cmp(&y.bytes()),
        (Bson::Boolean(x), Bson::Boolean(y)) => x.cmp(y),
        (Bson::DateTime(x), Bson::DateTime(y)) => {
            x.timestamp_millis().cmp(&y.timestamp_millis())
        }
        (Bson::Timestamp(x), Bson::Timestamp(y)) => {
            x.time.cmp(&y.time).then_with(|| x.increment.cmp(&y.increment))
        }
        (Bson::RegularExpression(x), Bson::RegularExpression(y)) => x
            .pattern
            .as_str()
            .cmp(y.pattern.as_str())
            .then_with(|| x.options.as_str().cmp(y.options.as_str())),
        (Bson::JavaScriptCode(x), Bson::JavaScriptCode(y)) => x.cmp(y),
        (Bson::JavaScriptCodeWithScope(x), Bson::JavaScriptCodeWithScope(y)) => x
            .code
            .cmp(&y.code)
            .then_with(|| cmp_documents(&x.scope, &y.scope)),
        _ => Ordering::Equal,
    }
}

fn cmp_binary_subtype(a: &bson::spec::BinarySubtype, b: &bson::spec::BinarySubtype) -> Ordering {
    fn rank(s: &bson::spec::BinarySubtype) -> u8 {
        u8::from(*s)
    }
    rank(a).cmp(&rank(b))
}

/// BSON object order: key/value pairs in stored order, key first.
fn cmp_documents(a: &Document, b: &Document) -> Ordering {
    let mut left = a.iter();
    let mut right = b.iter();
    loop {
        match (left.next(), right.next()) {
            (Some((ka, va)), Some((kb, vb))) => {
                let by_key = ka.cmp(kb);
                if by_key != Ordering::Equal {
                    return by_key;
                }
                let by_value = compare_bson(va, vb);
                if by_value != Ordering::Equal {
                    return by_value;
                }
            }
            (Some(_), None) => return Ordering::Greater,
            (None, Some(_)) => return Ordering::Less,
            (None, None) => return Ordering::Equal,
        }
    }
}

fn cmp_arrays(a: &[Bson], b: &[Bson]) -> Ordering {
    for (x, y) in a.iter().zip(b.iter()) {
        let cmp = compare_bson(x, y);
        if cmp != Ordering::Equal {
            return cmp;
        }
    }
    a.len().cmp(&b.len())
}

// ---------------------------------------------------------------------------
// Canonical BSON literal bytes (`LiteralValue::Bson`)
// ---------------------------------------------------------------------------

/// The type byte plus payload of one BSON value, without its element name.
pub fn bson_value_bytes(value: &Bson) -> Vec<u8> {
    let mut doc = Document::new();
    doc.insert("v", value.clone());
    let bytes = doc.to_vec().unwrap_or_default();
    if bytes.len() < 4 + 1 + 2 + 1 {
        return Vec::new();
    }
    let type_byte = bytes[4];
    let mut out = vec![type_byte];
    out.extend_from_slice(&bytes[4 + 1 + 2..bytes.len() - 1]);
    out
}

/// The inverse of [`bson_value_bytes`].
pub fn bson_from_value_bytes(raw: &[u8]) -> Option<Bson> {
    if raw.len() < 2 {
        return None;
    }
    let type_byte = raw[0];
    let payload = &raw[1..];
    let total = 4 + 1 + 1 + payload.len() + 1;
    let mut doc = Vec::with_capacity(total);
    doc.extend_from_slice(&(total as i32).to_le_bytes());
    doc.push(type_byte);
    doc.push(0);
    doc.extend_from_slice(payload);
    doc.push(0);
    Document::from_reader(&doc[..]).ok()?.get("").cloned()
}

// ---------------------------------------------------------------------------
// Index definitions, order-key encoding and TTL visibility (T065, T067, T068)
// ---------------------------------------------------------------------------
//
// The index sidecar is an ordinary `kv_store` container named
// `__mdb.idx.<collection>` in the collection's namespace (data-model §2, §4):
//
// - `__def/<name>` holds the BSON definition,
// - `k/<hex index id>/<order key>/<hex document key>` is one entry.
//
// Encoding and comparison live beside [`compare_bson`] so this crate keeps the
// single MongoDB comparator (research R8); the handler assembles keys and
// never re-implements BSON ordering.

/// The sidecar container name for a collection's indexes (data-model §2).
pub fn index_sidecar_name(collection: &str) -> String {
    format!("__mdb.idx.{collection}")
}

/// One `__def/` row (data-model §4).
#[derive(Debug, Clone, PartialEq)]
pub struct IndexDef {
    pub name: String,
    /// Indexed fields in index order with `descending` per field.
    pub key: Vec<(String, bool)>,
    pub unique: bool,
    pub expire_after_seconds: Option<i64>,
}

impl IndexDef {
    /// The definition's catalog key, which is also its stable index id.
    pub fn def_key(&self) -> String {
        format!("__def/{}", self.name)
    }

    /// Lowercase hex of the index id, used in entry keys.
    pub fn id_hex(&self) -> String {
        hex_encode(self.def_key().as_bytes())
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 {
        return None;
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks(2) {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push((hi * 16 + lo) as u8);
    }
    Some(out)
}

fn bson_integer(value: &Bson) -> Option<i64> {
    match value {
        Bson::Int32(v) => Some(*v as i64),
        Bson::Int64(v) => Some(*v),
        Bson::Double(v) => Some(*v as i64),
        _ => None,
    }
}

/// A `1` / `-1` key direction; anything else is not a direction this protocol
/// stores (`createIndexes` refuses those by name before writing).
fn key_direction(value: &Bson) -> Option<bool> {
    match value {
        Bson::Int32(1) | Bson::Int64(1) => Some(false),
        Bson::Int32(-1) | Bson::Int64(-1) => Some(true),
        Bson::Double(v) if *v == 1.0 => Some(false),
        Bson::Double(v) if *v == -1.0 => Some(true),
        _ => None,
    }
}

/// Parse one `__def/` BSON document. A malformed definition is skipped rather
/// than guessed at.
pub fn parse_index_def(document: &Document) -> Option<IndexDef> {
    let name = document.get_str("name").ok()?.to_string();
    let key_doc = document.get_document("key").ok()?;
    let mut key = Vec::new();
    for (field, direction) in key_doc {
        key.push((field.clone(), key_direction(direction)?));
    }
    if key.is_empty() {
        return None;
    }
    Some(IndexDef {
        name,
        key,
        unique: document.get_bool("unique").unwrap_or(false),
        expire_after_seconds: document.get("expireAfterSeconds").and_then(bson_integer),
    })
}

/// Every index definition of one collection, in `__def/` key order.
pub fn index_defs(catalog: &ContainerCatalog, namespace: &str, table: &str) -> Vec<IndexDef> {
    let Ok(sidecar) = catalog.describe(namespace, &index_sidecar_name(table)) else {
        return Vec::new();
    };
    if sidecar.model != L3Model::KvStore {
        return Vec::new();
    }
    let Ok(keys) = catalog.keys(sidecar.id) else {
        return Vec::new();
    };
    let mut defs = Vec::new();
    for key in keys {
        if !key.starts_with("__def/") {
            continue;
        }
        let Ok(Some(raw)) = catalog.get(sidecar.id, &key) else {
            continue;
        };
        let Ok(document) = Document::from_reader(raw) else {
            continue;
        };
        if let Some(def) = parse_index_def(&document) {
            defs.push(def);
        }
    }
    defs
}

/// The sidecar container id when the collection has one.
pub fn index_sidecar(catalog: &ContainerCatalog, namespace: &str, table: &str) -> Option<ContainerId> {
    catalog
        .describe(namespace, &index_sidecar_name(table))
        .ok()
        .filter(|container| container.model == L3Model::KvStore)
        .map(|container| container.id)
}

/// Entry key for one index order key and document key (data-model §5).
pub fn index_entry_key(def: &IndexDef, order_key: &str, document_key: &str) -> String {
    format!(
        "k/{}/{}/{}",
        def.id_hex(),
        order_key,
        hex_encode(document_key.as_bytes())
    )
}

/// Key prefix for a (possibly partial) order key. A compound equality prefix is
/// a byte prefix of every full order key that shares it, so the sorted catalog
/// keys under this prefix are exactly that index range.
pub fn index_scan_prefix(def: &IndexDef, order_key_prefix: &str) -> String {
    format!("k/{}/{}", def.id_hex(), order_key_prefix)
}

/// Order-preserving encoding of one BSON value (data-model §8).
fn push_segment(out: &mut Vec<u8>, value: &Bson) {
    match value {
        // MinKey is lowest; MaxKey is highest. JavaScript classes stay below
        // MaxKey so the encoding order matches `compare_bson`.
        Bson::MinKey => out.push(0x01),
        Bson::MaxKey => out.push(0xff),
        Bson::Null | Bson::Undefined => out.push(0x02),
        Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_) => {
            out.push(0x03);
            out.extend_from_slice(&encode_number(value));
        }
        Bson::String(text) | Bson::Symbol(text) => {
            out.push(0x04);
            out.extend_from_slice(text.as_bytes());
            out.push(0x00);
        }
        Bson::Document(document) => {
            out.push(0x05);
            out.extend_from_slice(&(document.len() as u32).to_be_bytes());
            for (field, item) in document {
                out.extend_from_slice(field.as_bytes());
                out.push(0x00);
                push_segment(out, item);
            }
        }
        Bson::Array(items) => {
            out.push(0x06);
            out.extend_from_slice(&(items.len() as u32).to_be_bytes());
            for item in items {
                push_segment(out, item);
            }
        }
        Bson::Binary(binary) => {
            out.push(0x07);
            out.push(u8::from(binary.subtype));
            out.extend_from_slice(&binary.bytes);
        }
        Bson::ObjectId(oid) => {
            out.push(0x08);
            out.extend_from_slice(&oid.bytes());
        }
        Bson::Boolean(flag) => {
            out.push(0x09);
            out.push(u8::from(*flag));
        }
        Bson::DateTime(date) => {
            out.push(0x0a);
            out.extend_from_slice(&biased_i64(date.timestamp_millis()));
        }
        Bson::Timestamp(stamp) => {
            out.push(0x0b);
            out.extend_from_slice(&biased_i32(stamp.time as i32));
            out.extend_from_slice(&biased_i32(stamp.increment as i32));
        }
        Bson::RegularExpression(regex) => {
            out.push(0x0c);
            out.extend_from_slice(regex.pattern.as_str().as_bytes());
            out.push(0x00);
            out.extend_from_slice(regex.options.as_str().as_bytes());
            out.push(0x00);
        }
        Bson::JavaScriptCode(code) => {
            out.push(0x0e);
            out.extend_from_slice(code.as_bytes());
            out.push(0x00);
        }
        Bson::JavaScriptCodeWithScope(code) => {
            out.push(0x0f);
            out.extend_from_slice(code.code.as_bytes());
            out.push(0x00);
            push_segment(out, &Bson::Document(code.scope.clone()));
        }
        Bson::DbPointer(_) => {
            // `DbPointer` compares in the ObjectId class; its fields are not
            // exposed by the codec, so the segment carries the class only.
            out.push(0x08);
        }
    }
}

/// One total-order 8-byte encoding shared by int32/int64/double/decimal.
/// NaN is a distinguished all-zero payload that sorts before every number.
fn encode_number(value: &Bson) -> [u8; 8] {
    let number = match value {
        Bson::Int32(v) => *v as f64,
        Bson::Int64(v) => *v as f64,
        Bson::Double(v) => *v,
        Bson::Decimal128(v) => v.to_string().parse::<f64>().unwrap_or(f64::NAN),
        _ => f64::NAN,
    };
    if number.is_nan() {
        return [0u8; 8];
    }
    let number = if number == 0.0 { 0.0 } else { number };
    let bits = number.to_bits();
    let biased = if bits & (1 << 63) != 0 {
        !bits
    } else {
        bits | (1 << 63)
    };
    biased.to_be_bytes()
}

fn biased_i64(value: i64) -> [u8; 8] {
    ((value as u64) ^ (1 << 63)).to_be_bytes()
}

fn biased_i32(value: i32) -> [u8; 4] {
    ((value as u32) ^ (1 << 31)).to_be_bytes()
}

/// The field values an index entry is built from. A missing field indexes as
/// `null`; an array field is multikey and contributes one entry per element.
fn index_field_values(value: Option<&Bson>) -> Vec<Bson> {
    match value {
        Some(Bson::Array(items)) if !items.is_empty() => items.clone(),
        Some(other) => vec![other.clone()],
        None => vec![Bson::Null],
    }
}

/// Every order key (lowercase hex) one document contributes to an index.
/// A compound multikey index contributes the cross product of its field values.
pub fn order_keys(def: &IndexDef, document: &Document) -> Vec<String> {
    let mut combinations: Vec<Vec<u8>> = vec![Vec::new()];
    for (field, descending) in &def.key {
        let values = index_field_values(resolve_path(document, field));
        let mut segments = Vec::with_capacity(values.len());
        for value in values {
            let mut segment = Vec::new();
            push_segment(&mut segment, &value);
            if *descending {
                for byte in &mut segment {
                    *byte = 0xff - *byte;
                }
            }
            segments.push(segment);
        }
        let mut next = Vec::with_capacity(combinations.len().saturating_mul(segments.len()));
        for prefix in &combinations {
            for segment in &segments {
                let mut combined = prefix.clone();
                combined.extend_from_slice(segment);
                next.push(combined);
                // A pathological array of arrays must not allocate without
                // bound; the first entries are enough to keep uniqueness honest.
                if next.len() >= 4096 {
                    break;
                }
            }
            if next.len() >= 4096 {
                break;
            }
        }
        combinations = next;
    }
    combinations.into_iter().map(|key| hex_encode(&key)).collect()
}

/// Number of leading index fields equality-constrained by `equalities`, or
/// `None` when even the first field is not a usable equality.
pub fn equality_prefix(def: &IndexDef, equalities: &[(String, Bson)]) -> Option<usize> {
    let mut count = 0;
    for (field, _) in &def.key {
        let Some((_, value)) = equalities.iter().find(|(name, _)| name == field) else {
            break;
        };
        // An array or regex equality is not one key in a multikey index.
        if matches!(value, Bson::Array(_) | Bson::RegularExpression(_)) {
            break;
        }
        count += 1;
    }
    (count > 0).then_some(count)
}

/// Hex order key for the leading equality run of an index.
pub fn prefix_order_key(def: &IndexDef, equalities: &[(String, Bson)], fields: usize) -> String {
    let mut out = Vec::new();
    for (field, descending) in def.key.iter().take(fields) {
        let value = equalities
            .iter()
            .find(|(name, _)| name == field)
            .map(|(_, value)| value)
            .unwrap_or(&Bson::Null);
        let mut segment = Vec::new();
        push_segment(&mut segment, value);
        if *descending {
            for byte in &mut segment {
                *byte = 0xff - *byte;
            }
        }
        out.extend_from_slice(&segment);
    }
    hex_encode(&out)
}

/// The index with the longest usable equality prefix (T067).
pub fn choose_index(
    defs: &[IndexDef],
    equalities: &[(String, Bson)],
) -> Option<(IndexDef, usize)> {
    let mut best: Option<(IndexDef, usize)> = None;
    for def in defs {
        let Some(fields) = equality_prefix(def, equalities) else {
            continue;
        };
        if best.as_ref().map(|(_, n)| fields > *n).unwrap_or(true) {
            best = Some((def.clone(), fields));
        }
    }
    best
}

/// Order-key equality constraints carried by a scan (populated by the handler's
/// lowering, evaluated here).
pub fn equality_constraints(predicates: &[Expr]) -> Vec<(String, Bson)> {
    let mut out = Vec::new();
    for predicate in predicates {
        let Expr::Binary {
            op: BinaryOp::Eq,
            left,
            right,
        } = predicate
        else {
            continue;
        };
        let (Expr::Column(column), Expr::Literal(LiteralValue::Bson(raw))) =
            (left.as_ref(), right.as_ref())
        else {
            continue;
        };
        let Some(value) = bson_from_value_bytes(raw) else {
            continue;
        };
        out.push((column.name.clone(), value));
    }
    out
}

/// Earliest expiry-relevant instant in a TTL field value (array = earliest
/// element, data-model §9).
fn ttl_instant(value: &Bson) -> Option<i64> {
    match value {
        Bson::DateTime(date) => Some(date.timestamp_millis()),
        Bson::Timestamp(stamp) => Some(stamp.time as i64 * 1000),
        Bson::Array(items) => items.iter().filter_map(ttl_instant).min(),
        _ => None,
    }
}

/// Whether a document is past one of its TTL instants.
pub fn hidden_by_ttl(defs: &[IndexDef], document: &Document, now_millis: i64) -> bool {
    defs.iter()
        .filter(|def| def.expire_after_seconds.is_some())
        .any(|def| {
            let Some((field, _)) = def.key.first() else {
                return false;
            };
            let Some(value) = resolve_path(document, field) else {
                return false;
            };
            let Some(instant) = ttl_instant(value) else {
                return false;
            };
            let seconds = def.expire_after_seconds.unwrap_or(0);
            instant.saturating_add(seconds.saturating_mul(1000)) < now_millis
        })
}

/// Dot-separated field paths referenced by a lowered filter or sort expression.
fn collect_expr_field_paths(expr: &Expr, paths: &mut BTreeSet<String>) {
    match expr {
        Expr::Column(column) => {
            paths.insert(column.name.clone());
        }
        Expr::Literal(_) => {}
        Expr::Unary { expr, .. } => collect_expr_field_paths(expr, paths),
        Expr::Binary { left, right, .. } => {
            collect_expr_field_paths(left, paths);
            collect_expr_field_paths(right, paths);
        }
        Expr::Between {
            expr,
            low,
            high,
            ..
        } => {
            collect_expr_field_paths(expr, paths);
            collect_expr_field_paths(low, paths);
            collect_expr_field_paths(high, paths);
        }
        Expr::InList { expr, list, .. } => {
            collect_expr_field_paths(expr, paths);
            for item in list {
                collect_expr_field_paths(item, paths);
            }
        }
        Expr::Call { args, .. } => {
            for arg in args {
                collect_expr_field_paths(arg, paths);
            }
        }
        Expr::Cast { expr, .. } => collect_expr_field_paths(expr, paths),
        Expr::GroupKey(_)
        | Expr::AggregateRef(_)
        | Expr::WindowRef(_)
        | Expr::ScalarSubquery(_)
        | Expr::Exists { .. } => {}
    }
}

/// Field paths that must be present to evaluate filter, sort keys, and TTL hiding
/// during a sorted-find heap scan (without decoding unreferenced payload columns).
fn collect_sorted_find_scan_paths(
    filter: Option<&Expr>,
    sort: &SortNode,
    ttl_defs: &[IndexDef],
) -> BTreeSet<String> {
    let mut paths = BTreeSet::new();
    if let Some(predicate) = filter {
        collect_expr_field_paths(predicate, &mut paths);
    }
    for key in &sort.keys {
        collect_expr_field_paths(&key.expr, &mut paths);
    }
    for def in ttl_defs {
        if def.expire_after_seconds.is_some() {
            for (field, _) in &def.key {
                paths.insert(field.clone());
            }
        }
    }
    paths
}

/// Sorted-find heap scans can use catalog keys alone when only `_id` is needed.
fn sorted_find_scan_without_row_get(
    paths: &BTreeSet<String>,
    ttl_defs: &[IndexDef],
) -> bool {
    ttl_defs.is_empty() && paths.iter().all(|path| path == "_id")
}

fn bson_id_from_catalog_key(key: &str) -> Bson {
    let Some(rest) = key.strip_prefix("mdb1:") else {
        return Bson::String(key.to_string());
    };
    let Some(raw) = hex_decode(rest) else {
        return Bson::String(key.to_string());
    };
    bson_from_value_bytes(&raw).unwrap_or(Bson::String(key.to_string()))
}

fn document_from_catalog_key(key: &str) -> Document {
    let mut document = Document::new();
    document.insert("_id", bson_id_from_catalog_key(key));
    document
}

fn sparse_paths_found(document: &Document, paths: &BTreeSet<String>) -> bool {
    paths
        .iter()
        .all(|path| resolve_path(document, path).is_some())
}

fn field_path_needed(field: &str, prefix: &str, paths: &BTreeSet<String>) -> bool {
    let full = if prefix.is_empty() {
        field.to_string()
    } else {
        format!("{prefix}.{field}")
    };
    if paths.contains(&full) {
        return true;
    }
    let child_prefix = format!("{full}.");
    paths.iter().any(|path| path.starts_with(&child_prefix))
}

fn materialize_bson_ref(
    value: RawBsonRef<'_>,
    path: &str,
    paths: &BTreeSet<String>,
) -> Result<Bson, ExecError> {
    let child_prefix = format!("{path}.");
    let has_child_paths = paths.iter().any(|candidate| candidate.starts_with(&child_prefix));
    match value {
        RawBsonRef::Document(raw) if has_child_paths => {
            let mut out = Document::new();
            for element in raw.iter_elements() {
                let element = element
                    .map_err(|error| ExecError::Msg(format!("document_scan:decode:{error}")))?;
                let key = element.key().as_str();
                if field_path_needed(key, path, paths) {
                    let child_path = if path.is_empty() {
                        key.to_string()
                    } else {
                        format!("{path}.{key}")
                    };
                    let raw_value = element
                        .value()
                        .map_err(|error| ExecError::Msg(format!("document_scan:decode:{error}")))?;
                    out.insert(
                        key.to_string(),
                        materialize_bson_ref(raw_value, &child_path, paths)?,
                    );
                }
            }
            Ok(Bson::Document(out))
        }
        RawBsonRef::Array(raw) if has_child_paths => {
            let mut items = Vec::new();
            let mut index = 0usize;
            for element in raw.iter_elements() {
                let element = element
                    .map_err(|error| ExecError::Msg(format!("document_scan:decode:{error}")))?;
                let child_path = format!("{path}.{index}");
                index += 1;
                if paths.contains(&child_path)
                    || paths
                        .iter()
                        .any(|candidate| candidate.starts_with(&format!("{child_path}.")))
                {
                    let raw_value = element
                        .value()
                        .map_err(|error| ExecError::Msg(format!("document_scan:decode:{error}")))?;
                    items.push(materialize_bson_ref(raw_value, &child_path, paths)?);
                } else {
                    items.push(Bson::Null);
                }
            }
            Ok(Bson::Array(items))
        }
        other => Bson::try_from(other).map_err(|error| ExecError::Msg(format!("bson:{error}"))),
    }
}

/// Decode only the BSON fields needed to evaluate predicates and sort keys,
/// stopping before later unreferenced payload fields.
fn sparse_document_from_raw(raw: &[u8], paths: &BTreeSet<String>) -> Result<Document, ExecError> {
    let raw_doc = RawDocument::from_bytes(raw)
        .map_err(|error| ExecError::Msg(format!("document_scan:decode:{error}")))?;
    let mut out = Document::new();
    for element in raw_doc.iter_elements() {
        let element =
            element.map_err(|error| ExecError::Msg(format!("document_scan:decode:{error}")))?;
        let key = element.key().as_str();
        if field_path_needed(key, "", paths) {
            let raw_value = element
                .value()
                .map_err(|error| ExecError::Msg(format!("document_scan:decode:{error}")))?;
            out.insert(
                key.to_string(),
                materialize_bson_ref(raw_value, key, paths)?,
            );
            if sparse_paths_found(&out, paths) {
                return Ok(out);
            }
        }
    }
    Ok(out)
}

/// Whether a document is currently hidden by any TTL index of its collection.
/// The `_id` fast path and the scan both call this, so a stale row is never
/// served while the background pass has not run yet (data-model §9).
pub fn doc_hidden_by_ttl(
    catalog: &ContainerCatalog,
    namespace: &str,
    table: &str,
    document: &Document,
    now_millis: i64,
) -> bool {
    let defs = index_defs(catalog, namespace, table);
    hidden_by_ttl(&defs, document, now_millis)
}

/// Background TTL pass (T069): durable-delete every expired document and its
/// index entries. Returns how many documents were removed.
pub fn sweep_expired(catalog: &mut ContainerCatalog, now_millis: i64) -> usize {
    sweep_expired_by_namespace(catalog, now_millis)
        .into_iter()
        .map(|(_, removed)| removed)
        .sum()
}

/// The same pass, keeping the removed count per namespace so an owner can
/// record `spacestorage_mongodb_ttl_deletes_total{namespace}` (`026` T098).
pub fn sweep_expired_by_namespace(
    catalog: &mut ContainerCatalog,
    now_millis: i64,
) -> Vec<(String, usize)> {
    let targets: Vec<(ContainerId, String, String)> = catalog
        .list()
        .filter(|container| container.model == L3Model::DocumentStore)
        .map(|container| {
            (
                container.id,
                container.namespace.as_str().to_string(),
                container.name.as_str().to_string(),
            )
        })
        .collect();
    let mut removed: std::collections::BTreeMap<String, usize> =
        std::collections::BTreeMap::new();
    for (id, namespace, table) in targets {
        let defs = index_defs(catalog, &namespace, &table);
        if !defs.iter().any(|def| def.expire_after_seconds.is_some()) {
            continue;
        }
        let sidecar = index_sidecar(catalog, &namespace, &table);
        let Ok(keys) = catalog.keys(id) else {
            continue;
        };
        for key in keys {
            let Ok(Some(raw)) = catalog.get(id, &key) else {
                continue;
            };
            let Ok(document) = Document::from_reader(raw) else {
                continue;
            };
            if !hidden_by_ttl(&defs, &document, now_millis) {
                continue;
            }
            if let Some(sidecar) = sidecar {
                for def in &defs {
                    for order_key in order_keys(def, &document) {
                        let entry = index_entry_key(def, &order_key, &key);
                        let _ = catalog.delete_row(sidecar, &entry);
                    }
                }
            }
            if catalog.delete_row(id, &key).unwrap_or(false) {
                *removed.entry(namespace.clone()).or_insert(0) += 1;
            }
        }
    }
    removed.into_iter().collect()
}

/// TTL sweep that commits durable deletes when a commit service is wired (`030` T123).
pub async fn sweep_expired_committed(
    catalog: &std::sync::Arc<std::sync::RwLock<spacestorage_types::ContainerCatalog>>,
    commit: std::sync::Arc<dyn spacestorage_commit::CommitService>,
    now_millis: i64,
    _quorum: &str,
) -> Vec<(String, usize)> {
    let targets: Vec<(ContainerId, String, String)> = catalog
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .list()
        .filter(|container| container.model == L3Model::DocumentStore)
        .map(|container| {
            (
                container.id,
                container.namespace.as_str().to_string(),
                container.name.as_str().to_string(),
            )
        })
        .collect();
    let mut removed: std::collections::BTreeMap<String, usize> =
        std::collections::BTreeMap::new();
    for (id, namespace, table) in targets {
        let (defs, sidecar, keys, sidecar_name) = {
            let cat = catalog.read().unwrap_or_else(|e| e.into_inner());
            let defs = index_defs(&cat, &namespace, &table);
            if !defs.iter().any(|def| def.expire_after_seconds.is_some()) {
                continue;
            }
            let sidecar = index_sidecar(&cat, &namespace, &table);
            let sidecar_name = index_sidecar_name(&table);
            let keys = cat.keys(id).unwrap_or_default();
            (defs, sidecar, keys, sidecar_name)
        };
        for key in keys {
            let document = {
                let cat = catalog.read().unwrap_or_else(|e| e.into_inner());
                let Ok(Some(raw)) = cat.get(id, &key) else {
                    continue;
                };
                Document::from_reader(raw).ok()
            };
            let Some(document) = document else {
                continue;
            };
            if !hidden_by_ttl(&defs, &document, now_millis) {
                continue;
            }
            let mut index_ok = true;
            if let Some(sidecar) = sidecar {
                for def in &defs {
                    for order_key in order_keys(def, &document) {
                        let entry = index_entry_key(def, &order_key, &key);
                        if commit
                            .commit(spacestorage_commit::CommitRequest {
                                namespace: namespace.clone(),
                                container: sidecar_name.clone(),
                                key: entry.as_bytes().to_vec(),
                                mutation: spacestorage_commit::Mutation::Delete,
                                level: None,
                                idempotency: None,
                                expected: None,
                                leadership: None,
                            })
                            .await
                            .is_err()
                        {
                            index_ok = false;
                            break;
                        }
                        catalog
                            .write()
                            .unwrap_or_else(|e| e.into_inner())
                            .delete_applied(sidecar, &entry);
                    }
                    if !index_ok {
                        break;
                    }
                }
            }
            if !index_ok {
                continue;
            }
            if commit
                .commit(spacestorage_commit::CommitRequest {
                    namespace: namespace.clone(),
                    container: table.clone(),
                    key: key.as_bytes().to_vec(),
                    mutation: spacestorage_commit::Mutation::Delete,
                    level: None,
                    idempotency: None,
                    expected: None,
                    leadership: None,
                })
                .await
                .is_err()
            {
                continue;
            }
            if catalog
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .delete_applied(id, &key)
            {
                *removed.entry(namespace.clone()).or_insert(0) += 1;
            }
        }
    }
    removed.into_iter().collect()
}

fn literal_to_bson(value: &LiteralValue) -> Result<Bson, ExecError> {
    Ok(match value {
        LiteralValue::UInt(v) => Bson::Int64(*v as i64),
        LiteralValue::Int(v) => Bson::Int64(*v),
        LiteralValue::Float(v) => Bson::Double(*v),
        LiteralValue::Float32(v) => Bson::Double(*v as f64),
        LiteralValue::String(v) => Bson::String(v.clone()),
        LiteralValue::Bool(v) => Bson::Boolean(*v),
        LiteralValue::Null => Bson::Null,
        LiteralValue::DateTime(v) => {
            Bson::DateTime(bson::DateTime::from_millis(v.saturating_mul(1000)))
        }
        LiteralValue::Date(v) => {
            Bson::DateTime(bson::DateTime::from_millis(*v as i64 * 86_400_000))
        }
        LiteralValue::Array(items) => Bson::Array(
            items
                .iter()
                .map(literal_to_bson)
                .collect::<Result<Vec<_>, _>>()?,
        ),
        LiteralValue::Bson(raw) => bson_from_value_bytes(raw)
            .ok_or_else(|| ExecError::Msg("invalid_bson_literal".into()))?,
        other => {
            return Err(ExecError::NotSupported(format!(
                "document_scan:literal:{}",
                other.domain().report_name()
            )))
        }
    })
}

// ---------------------------------------------------------------------------
// Row evaluation
// ---------------------------------------------------------------------------

/// Resolve a dotted field path (`a.b`, `a.0`) against one document.
pub fn resolve_path<'a>(doc: &'a Document, path: &str) -> Option<&'a Bson> {
    let segments: Vec<&str> = path.split('.').collect();
    resolve_segments(doc, &segments)
}

fn resolve_segments<'a>(doc: &'a Document, segments: &[&str]) -> Option<&'a Bson> {
    let Some(first) = segments.first() else {
        return None;
    };
    let value = doc.get(*first)?;
    if segments.len() == 1 {
        return Some(value);
    }
    match value {
        Bson::Document(inner) => resolve_segments(inner, &segments[1..]),
        Bson::Array(items) => {
            let index: usize = segments[1].parse().ok()?;
            let item = items.get(index)?;
            if segments.len() == 2 {
                Some(item)
            } else {
                match item {
                    Bson::Document(inner) => resolve_segments(inner, &segments[2..]),
                    _ => None,
                }
            }
        }
        _ => None,
    }
}

fn truthy(value: &Bson) -> bool {
    matches!(value, Bson::Boolean(true))
}

/// Evaluate one expression against one document. A missing path is `None`.
pub fn eval_expr(expr: &Expr, doc: &Document) -> Result<Option<Bson>, ExecError> {
    Ok(match expr {
        Expr::Column(column) => resolve_path(doc, &column.name).cloned(),
        Expr::Literal(value) => Some(literal_to_bson(value)?),
        Expr::Unary { op, expr } => match op {
            UnaryOp::Not => Some(Bson::Boolean(!truthy(&eval_expr(expr, doc)?.unwrap_or(Bson::Null)))),
            UnaryOp::Neg => match eval_expr(expr, doc)? {
                Some(Bson::Int32(v)) => Some(Bson::Int32(-v)),
                Some(Bson::Int64(v)) => Some(Bson::Int64(-v)),
                Some(Bson::Double(v)) => Some(Bson::Double(-v)),
                _ => Some(Bson::Null),
            },
        },
        Expr::Binary { op, left, right } => {
            let l = eval_expr(left, doc)?;
            let r = eval_expr(right, doc)?;
            Some(Bson::Boolean(eval_binary(*op, l.as_ref(), r.as_ref())))
        }
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => {
            let v = eval_expr(expr, doc)?;
            let lo = eval_expr(low, doc)?;
            let hi = eval_expr(high, doc)?;
            let inside = matches_order(v.as_ref(), lo.as_ref(), |c| c != Ordering::Less)
                && matches_order(v.as_ref(), hi.as_ref(), |c| c != Ordering::Greater);
            Some(Bson::Boolean(inside != *negated))
        }
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let v = eval_expr(expr, doc)?;
            let mut found = false;
            for item in list {
                let item = eval_expr(item, doc)?;
                if values_equal(v.as_ref(), item.as_ref()) {
                    found = true;
                    break;
                }
            }
            Some(Bson::Boolean(found != *negated))
        }
        Expr::Call {
            function, args, ..
        } => Some(Bson::Boolean(eval_call(function, args, doc)?)),
        Expr::Cast { expr, .. } => eval_expr(expr, doc)?,
        // A document plan never contains these (the handler refuses them before
        // lowering), so a named refusal is honest rather than a fake value.
        Expr::GroupKey(_) | Expr::AggregateRef(_) | Expr::WindowRef(_) => {
            return Err(ExecError::NotSupported("document_scan:aggregate_ref_outside_aggregate".into()))
        }
        Expr::ScalarSubquery(_) | Expr::Exists { .. } => {
            return Err(ExecError::NotSupported("document_scan:subquery".into()))
        }
    })
}

/// Whether `expr` is true for `doc`.
pub fn eval_predicate(expr: &Expr, doc: &Document) -> Result<bool, ExecError> {
    Ok(truthy(&eval_expr(expr, doc)?.unwrap_or(Bson::Null)))
}

/// Ordering comparison with MongoDB type bracketing: values of different
/// non-numeric classes never match, and an array field matches when any element
/// matches.
fn matches_order(
    field: Option<&Bson>,
    literal: Option<&Bson>,
    accept: impl Fn(Ordering) -> bool,
) -> bool {
    let (Some(field), Some(literal)) = (field, literal) else {
        return false;
    };
    compare_matching(field, literal, &accept)
}

fn compare_matching(field: &Bson, literal: &Bson, accept: &impl Fn(Ordering) -> bool) -> bool {
    let compatible = bson_class(field) == bson_class(literal)
        || (bson_class(field) == 3 && bson_class(literal) == 3);
    if compatible && accept(compare_bson(field, literal)) {
        return true;
    }
    // An array field matches when any of its elements matches (MongoDB array
    // traversal; the array itself was already compared above).
    if let Bson::Array(items) = field {
        return items
            .iter()
            .any(|item| compare_matching(item, literal, accept));
    }
    false
}

fn values_equal(field: Option<&Bson>, literal: Option<&Bson>) -> bool {
    match (field, literal) {
        // A missing field and an explicit null each match `{a: null}`.
        (None, Some(Bson::Null)) | (Some(Bson::Null), None) | (None, None) => true,
        (Some(field), Some(literal)) => value_equals(field, literal),
        _ => false,
    }
}

fn value_equals(field: &Bson, literal: &Bson) -> bool {
    if compare_bson(field, literal) == Ordering::Equal {
        return true;
    }
    // `{a: 1}` matches an array field containing `1`; `{a: null}` matches an
    // array containing `null`.
    if let Bson::Array(items) = field {
        return items.iter().any(|item| value_equals(item, literal));
    }
    false
}

fn eval_binary(op: BinaryOp, left: Option<&Bson>, right: Option<&Bson>) -> bool {
    match op {
        BinaryOp::Eq => values_equal(left, right),
        BinaryOp::NotEq => !values_equal(left, right),
        BinaryOp::Lt => matches_order(left, right, |c| c == Ordering::Less),
        BinaryOp::LtEq => matches_order(left, right, |c| c != Ordering::Greater),
        BinaryOp::Gt => matches_order(left, right, |c| c == Ordering::Greater),
        BinaryOp::GtEq => matches_order(left, right, |c| c != Ordering::Less),
        BinaryOp::And => {
            let l = left.map(truthy).unwrap_or(false);
            let r = right.map(truthy).unwrap_or(false);
            l && r
        }
        BinaryOp::Or => {
            let l = left.map(truthy).unwrap_or(false);
            let r = right.map(truthy).unwrap_or(false);
            l || r
        }
        // Arithmetic never appears in a document predicate.
        BinaryOp::Add
        | BinaryOp::Sub
        | BinaryOp::Mul
        | BinaryOp::Div
        | BinaryOp::Mod => false,
    }
}

fn eval_call(function: &str, args: &[Expr], doc: &Document) -> Result<bool, ExecError> {
    match function {
        "mdb_exists" => {
            let path = field_name(args.first())?;
            let expected = args.get(1).and_then(|e| eval_expr(e, doc).ok().flatten());
            let exists = resolve_path(doc, path).is_some();
            let want = matches!(expected, Some(Bson::Boolean(true)));
            Ok(exists == want)
        }
        "mdb_type" => {
            let path = field_name(args.first())?;
            let wanted = args.get(1).and_then(|e| eval_expr(e, doc).ok().flatten());
            let Some(value) = resolve_path(doc, path) else {
                return Ok(false);
            };
            Ok(match wanted {
                Some(Bson::String(alias)) => type_alias_matches(value, &alias),
                Some(Bson::Int32(n)) => bson_type_number(value) == n as u8,
                Some(Bson::Int64(n)) => bson_type_number(value) == n as u8,
                Some(Bson::Double(n)) => bson_type_number(value) == n as u8,
                _ => false,
            })
        }
        "mdb_regex" => {
            let path = field_name(args.first())?;
            let pattern = string_arg(args.get(1), doc)?;
            let options = string_arg(args.get(2), doc).unwrap_or_default();
            let Some(value) = resolve_path(doc, path) else {
                return Ok(false);
            };
            Ok(regex_matches(value, &pattern, &options))
        }
        "mdb_size" => {
            let path = field_name(args.first())?;
            let wanted = args.get(1).and_then(|e| eval_expr(e, doc).ok().flatten());
            let Some(Bson::Array(items)) = resolve_path(doc, path) else {
                return Ok(false);
            };
            let want = match wanted {
                Some(Bson::Int32(n)) => n as i64,
                Some(Bson::Int64(n)) => n,
                Some(Bson::Double(n)) => n as i64,
                _ => return Ok(false),
            };
            Ok(items.len() as i64 == want)
        }
        "mdb_elem_match" => {
            let path = field_name(args.first())?;
            let Some(predicate) = args.get(1) else {
                return Ok(false);
            };
            let Some(Bson::Array(items)) = resolve_path(doc, path) else {
                return Ok(false);
            };
            for item in items {
                if let Bson::Document(element) = item {
                    if eval_predicate(predicate, element)? {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        }
        other => Err(ExecError::NotSupported(format!("document_scan:call:{other}"))),
    }
}

fn field_name(expr: Option<&Expr>) -> Result<&str, ExecError> {
    match expr {
        Some(Expr::Column(column)) => Ok(&column.name),
        Some(Expr::Literal(LiteralValue::String(name))) => Ok(name),
        _ => Err(ExecError::NotSupported(
            "document_scan:call_field_must_be_a_path".into(),
        )),
    }
}

fn string_arg(expr: Option<&Expr>, doc: &Document) -> Result<String, ExecError> {
    match expr.and_then(|e| eval_expr(e, doc).ok().flatten()) {
        Some(Bson::String(text)) => Ok(text),
        _ => Ok(String::new()),
    }
}

fn bson_type_number(value: &Bson) -> u8 {
    match value {
        Bson::Double(_) => 0x01,
        Bson::String(_) => 0x02,
        Bson::Document(_) => 0x03,
        Bson::Array(_) => 0x04,
        Bson::Binary(_) => 0x05,
        Bson::Undefined => 0x06,
        Bson::ObjectId(_) => 0x07,
        Bson::Boolean(_) => 0x08,
        Bson::DateTime(_) => 0x09,
        Bson::Null => 0x0a,
        Bson::RegularExpression(_) => 0x0b,
        Bson::DbPointer(_) => 0x0c,
        Bson::JavaScriptCode(_) => 0x0d,
        Bson::Symbol(_) => 0x0e,
        Bson::JavaScriptCodeWithScope(_) => 0x0f,
        Bson::Int32(_) => 0x10,
        Bson::Timestamp(_) => 0x11,
        Bson::Int64(_) => 0x12,
        Bson::Decimal128(_) => 0x13,
        Bson::MinKey => 0xff,
        Bson::MaxKey => 0x7f,
    }
}

fn type_alias_matches(value: &Bson, alias: &str) -> bool {
    match alias {
        "double" => matches!(value, Bson::Double(_)),
        "string" => matches!(value, Bson::String(_) | Bson::Symbol(_)),
        "object" => matches!(value, Bson::Document(_)),
        "array" => matches!(value, Bson::Array(_)),
        "binData" => matches!(value, Bson::Binary(_)),
        "objectId" => matches!(value, Bson::ObjectId(_)),
        "bool" => matches!(value, Bson::Boolean(_)),
        "date" => matches!(value, Bson::DateTime(_)),
        "null" => matches!(value, Bson::Null | Bson::Undefined),
        "regex" => matches!(value, Bson::RegularExpression(_)),
        "int" => matches!(value, Bson::Int32(_)),
        "timestamp" => matches!(value, Bson::Timestamp(_)),
        "long" => matches!(value, Bson::Int64(_)),
        "decimal" => matches!(value, Bson::Decimal128(_)),
        "minKey" => matches!(value, Bson::MinKey),
        "maxKey" => matches!(value, Bson::MaxKey),
        "number" => matches!(
            value,
            Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_)
        ),
        _ => false,
    }
}

fn regex_matches(value: &Bson, pattern: &str, options: &str) -> bool {
    let mut builder = regex::RegexBuilder::new(pattern);
    for flag in options.chars() {
        match flag {
            'i' => {
                builder.case_insensitive(true);
            }
            'm' => {
                builder.multi_line(true);
            }
            's' => {
                builder.dot_matches_new_line(true);
            }
            'x' => {
                builder.ignore_whitespace(true);
            }
            // The lowerer refuses unknown flags before execution; a stray one
            // here never becomes a silent non-match.
            _ => return false,
        }
    }
    let Ok(regex) = builder.build() else {
        return false;
    };
    match value {
        Bson::String(text) | Bson::Symbol(text) => regex.is_match(text),
        Bson::Array(items) => items
            .iter()
            .any(|item| matches!(item, Bson::String(text) | Bson::Symbol(text) if regex.is_match(text))),
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Node-tree evaluation
// ---------------------------------------------------------------------------

/// Run the lowered plan over `document_store` rows, returning BSON documents.
pub fn execute_document_rows(
    plan: &RelationalPlan,
    catalog: &SharedCatalog,
) -> Result<Vec<Document>, ExecError> {
    eval_node(&plan.root, catalog, &plan.settings)
}

// ---------------------------------------------------------------------------
// Bounded streaming find pages (031 T105)
// ---------------------------------------------------------------------------

/// Key-batch size for streaming scans: bounded key strings held at once.
const SCAN_KEY_PAGE: usize = 256;

#[derive(Debug, Clone)]
struct FindSpec {
    namespace: String,
    table: String,
    filter: Option<Expr>,
    project_items: Vec<Projection>,
    project_exclude: Vec<String>,
    project_keep_all: bool,
}

#[derive(Debug, Clone)]
struct FindParts {
    spec: FindSpec,
    sort: Option<SortNode>,
    skip: u64,
    limit: u64,
}

/// Decompose `Project?(Limit?(Sort?(Filter?(Scan))))` from `find_plan`.
fn decompose_find(plan: &RelationalPlan) -> Option<FindParts> {
    let mut node = &plan.root;
    let project = match node {
        RelationalNode::Project(project) => {
            node = &project.input;
            Some(project)
        }
        _ => None,
    };
    let limit_node = match node {
        RelationalNode::Limit(limit) => {
            node = &limit.input;
            Some(limit)
        }
        _ => None,
    };
    let sort = match node {
        RelationalNode::Sort(sort) => {
            node = &sort.input;
            Some(sort)
        }
        _ => None,
    };
    if let Some(sort) = sort {
        if sort.limit.is_some() || sort.offset != 0 {
            return None;
        }
    }
    let filter = match node {
        RelationalNode::Filter(filter) => {
            node = &filter.input;
            Some(filter.predicate.clone())
        }
        _ => None,
    };
    let RelationalNode::Scan(scan) = node else {
        return None;
    };
    let crate::columnar_ir::TableSource::User { database, table } = &scan.source else {
        return None;
    };
    let (skip, limit) = match limit_node {
        Some(limit) => (limit.offset, limit.limit),
        None => (0, u64::MAX),
    };
    let sort = sort.filter(|sort| !sort.keys.is_empty()).cloned();
    let project_items = project
        .map(|project| project.items.clone())
        .unwrap_or_default();
    let project_exclude = plan
        .settings
        .get("mdb.projection.exclude")
        .map(|s| {
            s.split(',')
                .filter(|p| !p.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let project_keep_all = plan
        .settings
        .get("mdb.projection.keep_all")
        .map(|v| v == "1" || v == "true")
        .unwrap_or(false);
    Some(FindParts {
        spec: FindSpec {
            namespace: database.clone(),
            table: table.clone(),
            filter,
            project_items,
            project_exclude,
            project_keep_all,
        },
        sort,
        skip,
        limit,
    })
}

/// Row window for one sorted-find page: bounded `limit`, or `batch_size` when
/// the plan has no limit (`limit == u64::MAX`, including MongoDB `limit: 0`).
fn sorted_find_page_row_limit(limit: u64, batch_size: usize) -> u64 {
    if limit == u64::MAX {
        batch_size.max(1) as u64
    } else {
        limit
    }
}

/// Top-K heap capacity for sorted find paging: rows skipped plus rows returned.
fn sorted_find_top_k_cap(skip: u64, limit: u64, batch_size: usize) -> Option<u64> {
    let rows = sorted_find_page_row_limit(limit, batch_size);
    skip.checked_add(rows)
        .filter(|k| *k <= usize::MAX as u64)
}

/// Whether [`execute_find_first_page`] can serve this plan with bounded memory.
pub fn can_execute_find_page(plan: &RelationalPlan, batch_size: usize) -> bool {
    let Some(parts) = decompose_find(plan) else {
        return false;
    };
    if parts.sort.is_some() {
        return sorted_find_top_k_cap(parts.skip, parts.limit, batch_size).is_some();
    }
    true
}

struct DocumentScanner<'a> {
    cat: &'a ContainerCatalog,
    container: ContainerId,
    ttl_defs: Vec<IndexDef>,
    now: i64,
    filter: Option<&'a Expr>,
    after: Option<String>,
    pending: VecDeque<String>,
    exhausted: bool,
    /// When set, only these field paths are decoded from each catalog row.
    sparse_paths: Option<&'a BTreeSet<String>>,
    /// Sorted top-K scan: derive `_id` from the catalog key without `get`.
    catalog_key_only: bool,
}

impl<'a> DocumentScanner<'a> {
    fn new(
        cat: &'a ContainerCatalog,
        container: ContainerId,
        namespace: &str,
        table: &str,
        filter: Option<&'a Expr>,
        after: Option<String>,
        sparse_paths: Option<&'a BTreeSet<String>>,
        catalog_key_only: bool,
    ) -> Self {
        let ttl_defs = index_defs(cat, namespace, table)
            .into_iter()
            .filter(|def| def.expire_after_seconds.is_some())
            .collect();
        Self {
            cat,
            container,
            ttl_defs,
            now: bson::DateTime::now().timestamp_millis(),
            filter,
            after,
            pending: VecDeque::new(),
            exhausted: false,
            sparse_paths,
            catalog_key_only,
        }
    }

    /// Next live document matching the lowered filter, in catalog key order.
    fn next_matching(&mut self) -> Result<Option<(String, Document)>, ExecError> {
        loop {
            if let Some(key) = self.pending.pop_front() {
                self.after = Some(key.clone());
                let doc = if self.catalog_key_only {
                    document_from_catalog_key(&key)
                } else {
                    let Some(raw) = self
                        .cat
                        .get(self.container, &key)
                        .map_err(|e| ExecError::Msg(format!("catalog:{e}")))?
                    else {
                        continue;
                    };
                    if let Some(paths) = self.sparse_paths {
                        sparse_document_from_raw(raw, paths).map_err(|error| {
                            ExecError::Msg(format!("document_scan:decode:{key}:{error}"))
                        })?
                    } else if let Ok(doc) = Document::from_reader(raw) {
                        doc
                    } else {
                        return Err(ExecError::Msg(format!("document_scan:decode:{key}")));
                    }
                };
                if !self.ttl_defs.is_empty() && hidden_by_ttl(&self.ttl_defs, &doc, self.now) {
                    continue;
                }
                if let Some(predicate) = self.filter {
                    if !eval_predicate(predicate, &doc)? {
                        continue;
                    }
                }
                return Ok(Some((key, doc)));
            }
            if self.exhausted {
                return Ok(None);
            }
            let (keys, _next) = self
                .cat
                .keys_page(
                    self.container,
                    self.after.as_deref(),
                    SCAN_KEY_PAGE,
                    None,
                )
                .map_err(|e| ExecError::Msg(format!("catalog:{e}")))?;
            if keys.is_empty() {
                self.exhausted = true;
                return Ok(None);
            }
            if keys.len() < SCAN_KEY_PAGE {
                self.exhausted = true;
            }
            self.pending.extend(keys);
        }
    }
}

#[derive(Debug, Clone)]
struct TopKEntry {
    keys: Vec<Bson>,
    seq: u64,
    descending: Vec<bool>,
    /// Catalog row key; full documents are loaded only for the returned page.
    doc_key: String,
}

impl PartialEq for TopKEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for TopKEntry {}

impl PartialOrd for TopKEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TopKEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        for (index, descending) in self.descending.iter().enumerate() {
            let cmp = compare_bson(&self.keys[index], &other.keys[index]);
            let cmp = if *descending { cmp.reverse() } else { cmp };
            if cmp != Ordering::Equal {
                return cmp;
            }
        }
        // Stable tie-break: earlier scan position sorts first.
        self.seq.cmp(&other.seq)
    }
}

/// Resumable state for a lazy find cursor. The first page kept at most one
/// batch; sorted bounded results keep their bounded top-K remainder.
#[derive(Debug, Clone)]
pub struct FindContinuation {
    spec: FindSpec,
    after_key: Option<String>,
    remaining_rows: u64,
    buffered: Option<Vec<Document>>,
    buffered_pos: usize,
    /// Unbounded sort re-scans with a heap of `skip + batch` instead of
    /// buffering the full ordered set (`031` INV-006).
    sort: Option<SortNode>,
    skip: u64,
    resort: bool,
}

/// One bounded find page plus its optional lazy continuation.
#[derive(Debug, Clone)]
pub struct FindFirstPage {
    pub rows: Vec<Document>,
    pub total_bytes: u64,
    pub continuation: Option<FindContinuation>,
}

/// Execute the first page of a supported find plan without collecting the full
/// matching set. `result_cap` permits an early exit once the total result size
/// already exceeds the protocol cap.
pub fn execute_find_first_page(
    plan: &RelationalPlan,
    catalog: &SharedCatalog,
    batch_size: usize,
    result_cap: u64,
) -> Result<FindFirstPage, ExecError> {
    let parts = decompose_find(plan)
        .ok_or_else(|| ExecError::NotSupported("document_scan:find_page_shape".into()))?;
    let cat = catalog.read().unwrap_or_else(|e| e.into_inner());
    let container = cat
        .describe(&parts.spec.namespace, &parts.spec.table)
        .map_err(|e| ExecError::Msg(format!("catalog:{e}")))?;
    if container.model != L3Model::DocumentStore {
        return Err(ExecError::NotSupported(format!(
            "document_scan:model:{}",
            container.model.machine_name()
        )));
    }
    let container_id = container.id;
    let batch_size = batch_size.max(1);

    if let Some(sort) = parts.sort.clone() {
        let unbounded = parts.limit == u64::MAX;
        let page_limit = sorted_find_page_row_limit(parts.limit, batch_size);
        let (rows, total_bytes, matched) = sorted_find_page(
            &cat,
            container_id,
            &parts.spec,
            &sort,
            parts.skip,
            page_limit,
            batch_size,
        )?;
        let continuation = if unbounded {
            (matched > parts.skip.saturating_add(rows.len() as u64)).then(|| FindContinuation {
                spec: parts.spec,
                after_key: None,
                remaining_rows: matched.saturating_sub(parts.skip.saturating_add(rows.len() as u64)),
                buffered: None,
                buffered_pos: 0,
                sort: Some(sort),
                skip: parts.skip.saturating_add(rows.len() as u64),
                resort: true,
            })
        } else {
            let mut iter = rows.into_iter();
            let first: Vec<Document> = iter.by_ref().take(batch_size).collect();
            let rest: Vec<Document> = iter.collect();
            let continuation = (!rest.is_empty()).then(|| FindContinuation {
                spec: parts.spec,
                after_key: None,
                remaining_rows: rest.len() as u64,
                buffered: Some(rest),
                buffered_pos: 0,
                sort: None,
                skip: 0,
                resort: false,
            });
            return Ok(FindFirstPage {
                rows: first,
                total_bytes,
                continuation,
            });
        };
        return Ok(FindFirstPage {
            rows,
            total_bytes,
            continuation,
        });
    }

    let spec = parts.spec;
    let unbounded = parts.limit == u64::MAX;
    let mut scanner = DocumentScanner::new(
        &cat,
        container_id,
        &spec.namespace,
        &spec.table,
        spec.filter.as_ref(),
        None,
        None,
        false,
    );
    let mut rows = Vec::new();
    let mut total_bytes = 0u64;
    let mut skip_remaining = parts.skip;
    let mut resume_after_key: Option<String> = None;
    let mut accepted_after_skip = 0u64;
    let mut capped = false;
    'page: loop {
        if rows.len() >= batch_size {
            break;
        }
        if !unbounded && accepted_after_skip >= parts.limit {
            break;
        }
        let Some((key, doc)) = scanner.next_matching()? else {
            break;
        };
        if skip_remaining > 0 {
            skip_remaining -= 1;
            continue;
        }
        accepted_after_skip += 1;
        let identity = identity_projection(&spec.project_items, &spec.project_exclude);
        let bytes = if identity {
            cat.get(container_id, &key)
                .map_err(|e| ExecError::Msg(format!("catalog:{e}")))?
                .map(|raw| raw.len() as u64)
                .unwrap_or(0)
        } else {
            0
        };
        let projected = project_one(
            doc,
            &spec.project_items,
            &spec.project_exclude,
            spec.project_keep_all,
        )?;
        let bytes = if identity {
            bytes
        } else {
            projected
                .to_vec()
                .map(|bytes| bytes.len() as u64)
                .unwrap_or(0)
        };
        let new_total = total_bytes.saturating_add(bytes);
        if new_total > result_cap {
            capped = true;
            total_bytes = new_total;
            rows.push(projected);
            break 'page;
        }
        total_bytes = new_total;
        rows.push(projected);
        if rows.len() == batch_size {
            resume_after_key = Some(key);
        }
    }
    let has_more = if capped {
        false
    } else if rows.len() < batch_size {
        false
    } else if !unbounded && accepted_after_skip >= parts.limit {
        false
    } else {
        scanner.next_matching()?.is_some()
    };
    let continuation = if has_more {
        let remaining_rows = if unbounded {
            u64::MAX
        } else {
            parts.limit.saturating_sub(accepted_after_skip)
        };
        Some(FindContinuation {
            spec,
            after_key: resume_after_key,
            remaining_rows,
            buffered: None,
            buffered_pos: 0,
            sort: None,
            skip: 0,
            resort: false,
        })
    } else {
        None
    };
    Ok(FindFirstPage {
        rows,
        total_bytes,
        continuation,
    })
}

fn sorted_find_page(
    cat: &ContainerCatalog,
    container_id: ContainerId,
    spec: &FindSpec,
    sort: &SortNode,
    skip: u64,
    limit: u64,
    batch_size: usize,
) -> Result<(Vec<Document>, u64, u64), ExecError> {
    let row_limit = sorted_find_page_row_limit(limit, batch_size);
    let k = sorted_find_top_k_cap(skip, limit, batch_size)
        .ok_or_else(|| ExecError::NotSupported("document_scan:find_page_shape".into()))?
        as usize;
    let ttl_defs = index_defs(cat, &spec.namespace, &spec.table)
        .into_iter()
        .filter(|def| def.expire_after_seconds.is_some())
        .collect::<Vec<_>>();
    let sparse_paths = collect_sorted_find_scan_paths(spec.filter.as_ref(), sort, &ttl_defs);
    let catalog_key_only =
        sorted_find_scan_without_row_get(&sparse_paths, &ttl_defs);
    let mut scanner = DocumentScanner::new(
        cat,
        container_id,
        &spec.namespace,
        &spec.table,
        spec.filter.as_ref(),
        None,
        if catalog_key_only {
            None
        } else {
            Some(&sparse_paths)
        },
        catalog_key_only,
    );
    let descending: Vec<bool> = sort.keys.iter().map(|key| key.descending).collect();
    let mut heap: BinaryHeap<TopKEntry> = BinaryHeap::new();
    let mut seq = 0u64;
    let mut matched = 0u64;
    while let Some((doc_key, doc)) = scanner.next_matching()? {
        matched = matched.saturating_add(1);
        let mut keys = Vec::with_capacity(sort.keys.len());
        for key in &sort.keys {
            keys.push(eval_expr(&key.expr, &doc)?.unwrap_or(Bson::Null));
        }
        let entry = TopKEntry {
            keys,
            seq,
            descending: descending.clone(),
            doc_key,
        };
        seq += 1;
        if heap.len() < k {
            heap.push(entry);
        } else if let Some(worst) = heap.peek() {
            if entry.cmp(worst) == Ordering::Less {
                heap.pop();
                heap.push(entry);
            }
        }
    }
    let mut entries = heap.into_vec();
    entries.sort();
    let mut rows = Vec::new();
    let mut total_bytes = 0u64;
    for entry in entries
        .into_iter()
        .skip(skip as usize)
        .take(row_limit as usize)
    {
        let Some(raw) = cat
            .get(container_id, &entry.doc_key)
            .map_err(|e| ExecError::Msg(format!("catalog:{e}")))?
        else {
            return Err(ExecError::Msg(format!(
                "document_scan:missing:{}",
                entry.doc_key
            )));
        };
        let doc = Document::from_reader(raw)
            .map_err(|_| ExecError::Msg(format!("document_scan:decode:{}", entry.doc_key)))?;
        let identity = identity_projection(&spec.project_items, &spec.project_exclude);
        let projected = project_one(
            doc,
            &spec.project_items,
            &spec.project_exclude,
            spec.project_keep_all,
        )?;
        total_bytes = total_bytes.saturating_add(if identity {
            raw.len() as u64
        } else {
            projected
                .to_vec()
                .map(|bytes| bytes.len() as u64)
                .unwrap_or(0)
        });
        rows.push(projected);
    }
    Ok((rows, total_bytes, matched))
}

/// Continue a lazy find cursor: return the next batch and whether more rows
/// remain. Bounded by the requested batch; an unsorted scan resumes strictly
/// after the last key handed out.
pub fn continue_find_page(
    continuation: &mut FindContinuation,
    catalog: &SharedCatalog,
    batch_size: usize,
) -> Result<(Vec<Document>, bool), ExecError> {
    let batch_size = batch_size.max(1);
    if continuation.resort {
        let Some(sort) = continuation.sort.clone() else {
            return Err(ExecError::Msg("cursor_state".into()));
        };
        let cat = catalog.read().unwrap_or_else(|e| e.into_inner());
        let container = cat
            .describe(&continuation.spec.namespace, &continuation.spec.table)
            .map_err(|e| ExecError::Msg(format!("catalog:{e}")))?;
        if container.model != L3Model::DocumentStore {
            return Err(ExecError::NotSupported(format!(
                "document_scan:model:{}",
                container.model.machine_name()
            )));
        }
        let (rows, _, matched) = sorted_find_page(
            &cat,
            container.id,
            &continuation.spec,
            &sort,
            continuation.skip,
            batch_size as u64,
            batch_size,
        )?;
        continuation.skip = continuation.skip.saturating_add(rows.len() as u64);
        continuation.remaining_rows = matched.saturating_sub(continuation.skip);
        let has_more = continuation.remaining_rows > 0;
        return Ok((rows, has_more));
    }
    let FindContinuation {
        spec,
        after_key,
        remaining_rows,
        buffered,
        buffered_pos,
        ..
    } = continuation;
    if let Some(buffered) = buffered.as_mut() {
        let start = *buffered_pos;
        let end = (start.saturating_add(batch_size)).min(buffered.len());
        let rows = buffered[start..end].to_vec();
        *buffered_pos = end;
        let has_more = end < buffered.len();
        if !has_more {
            *remaining_rows = 0;
        }
        return Ok((rows, has_more));
    }
    if *remaining_rows == 0 {
        return Ok((Vec::new(), false));
    }
    let cat = catalog.read().unwrap_or_else(|e| e.into_inner());
    let container = cat
        .describe(&spec.namespace, &spec.table)
        .map_err(|e| ExecError::Msg(format!("catalog:{e}")))?;
    if container.model != L3Model::DocumentStore {
        return Err(ExecError::NotSupported(format!(
            "document_scan:model:{}",
            container.model.machine_name()
        )));
    }
    let target = (batch_size as u64).min(*remaining_rows) as usize;
    let mut scanner = DocumentScanner::new(
        &cat,
        container.id,
        &spec.namespace,
        &spec.table,
        spec.filter.as_ref(),
        after_key.clone(),
        None,
        false,
    );
    let mut rows = Vec::with_capacity(target);
    let mut last_key = after_key.clone();
    let mut exhausted = false;
    while rows.len() < target {
        match scanner.next_matching()? {
            Some((key, doc)) => {
                last_key = Some(key);
                rows.push(project_one(
                    doc,
                    &spec.project_items,
                    &spec.project_exclude,
                    spec.project_keep_all,
                )?);
            }
            None => {
                exhausted = true;
                break;
            }
        }
    }
    *after_key = last_key;
    *remaining_rows = (*remaining_rows).saturating_sub(rows.len() as u64);
    let has_more = !exhausted && *remaining_rows > 0;
    if !has_more {
        *remaining_rows = 0;
    }
    Ok((rows, has_more))
}

fn eval_node(
    node: &RelationalNode,
    catalog: &SharedCatalog,
    settings: &BTreeMap<String, String>,
) -> Result<Vec<Document>, ExecError> {
    Ok(match node {
        RelationalNode::Scan(scan) => scan_rows(scan, catalog)?,
        RelationalNode::Filter(FilterNode { input, predicate }) => eval_node(input, catalog, settings)?
            .into_iter()
            .map(|row| Ok((eval_predicate(predicate, &row)?, row)))
            .collect::<Result<Vec<_>, ExecError>>()?
            .into_iter()
            .filter_map(|(keep, row)| keep.then_some(row))
            .collect(),
        RelationalNode::Project(project) => project_rows(project, catalog, settings)?,
        RelationalNode::Sort(sort) => sort_rows(sort, catalog, settings)?,
        RelationalNode::Limit(LimitNode {
            input,
            limit,
            offset,
        }) => eval_node(input, catalog, settings)?
            .into_iter()
            .skip(*offset as usize)
            .take(*limit as usize)
            .collect(),
        RelationalNode::Aggregate(aggregate) => aggregate_rows(aggregate, catalog, settings)?,
        RelationalNode::Join(join) => join_rows(join, catalog, settings)?,
        RelationalNode::ArrayJoin(array_join) => array_join_rows(array_join, catalog, settings)?,
        other => {
            return Err(ExecError::NotSupported(format!(
                "document_scan:node:{}",
                node_name(other)
            )))
        }
    })
}

fn node_name(node: &RelationalNode) -> &'static str {
    match node {
        RelationalNode::Scan(_) => "scan",
        RelationalNode::Values(_) => "values",
        RelationalNode::TableFunction(_) => "table_function",
        RelationalNode::Filter(_) => "filter",
        RelationalNode::ArrayJoin(_) => "array_join",
        RelationalNode::Project(_) => "project",
        RelationalNode::Sort(_) => "sort",
        RelationalNode::Limit(_) => "limit",
        RelationalNode::Insert(_) => "insert",
        RelationalNode::Ddl(_) => "ddl",
        RelationalNode::Explain(_) => "explain",
        RelationalNode::Join(_) => "join",
        RelationalNode::Aggregate(_) => "aggregate",
        RelationalNode::Window(_) => "window",
        RelationalNode::SetOp(_) => "set_op",
        RelationalNode::Catalog(_) => "catalog",
        RelationalNode::Distributed(_) => "distributed",
    }
}

fn scan_rows(scan: &ScanNode, catalog: &SharedCatalog) -> Result<Vec<Document>, ExecError> {
    let (namespace, table) = match &scan.source {
        crate::columnar_ir::TableSource::User { database, table } => (database, table),
        other => {
            return Err(ExecError::NotSupported(format!(
                "document_scan:source:{other:?}"
            )))
        }
    };
    let cat = catalog.read().unwrap_or_else(|e| e.into_inner());
    let container = cat
        .describe(namespace, table)
        .map_err(|e| ExecError::Msg(format!("catalog:{e}")))?;
    if container.model != spacestorage_types::L3Model::DocumentStore {
        return Err(ExecError::NotSupported(format!(
            "document_scan:model:{}",
            container.model.machine_name()
        )));
    }
    let id = container.id;
    let defs = index_defs(&cat, namespace, table);
    let ttl_defs: Vec<IndexDef> = defs
        .iter()
        .filter(|def| def.expire_after_seconds.is_some())
        .cloned()
        .collect();
    let now = bson::DateTime::now().timestamp_millis();

    // T067: an equality-prefix index range replaces the full key walk. The
    // scan predicates are the handler's lowered equality run, so the access
    // path never changes the answer, only the rows read.
    let equalities = equality_constraints(&scan.predicates);
    let range = choose_index(&defs, &equalities).and_then(|(def, fields)| {
        let sidecar = index_sidecar(&cat, namespace, table)?;
        Some((def, fields, sidecar))
    });
    let mut rows = Vec::new();
    if let Some((def, fields, sidecar)) = range {
        let prefix = index_scan_prefix(&def, &prefix_order_key(&def, &equalities, fields));
        let mut seen: Vec<String> = Vec::new();
        for entry in cat
            .keys(sidecar)
            .map_err(|e| ExecError::Msg(format!("catalog:{e}")))?
        {
            if !entry.starts_with(&prefix) {
                continue;
            }
            let Some(document_hex) = entry.rsplit('/').next() else {
                continue;
            };
            let Some(document_bytes) = hex_decode(document_hex) else {
                continue;
            };
            let Ok(document_key) = String::from_utf8(document_bytes) else {
                continue;
            };
            if seen.iter().any(|existing| existing == &document_key) {
                continue;
            }
            let Some(raw) = cat
                .get(id, &document_key)
                .map_err(|e| ExecError::Msg(format!("catalog:{e}")))?
            else {
                continue;
            };
            let Ok(document) = Document::from_reader(raw) else {
                return Err(ExecError::Msg(format!(
                    "document_scan:decode:{document_key}"
                )));
            };
            seen.push(document_key);
            rows.push(document);
        }
    } else {
        let keys = cat
            .keys(id)
            .map_err(|e| ExecError::Msg(format!("catalog:{e}")))?;
        rows.reserve(keys.len());
        for key in keys {
            let Some(raw) = cat
                .get(id, &key)
                .map_err(|e| ExecError::Msg(format!("catalog:{e}")))?
            else {
                continue;
            };
            let Ok(doc) = Document::from_reader(raw) else {
                return Err(ExecError::Msg(format!("document_scan:decode:{key}")));
            };
            rows.push(doc);
        }
    }
    // T068: TTL runs before `Filter` and before the scan predicates, so an
    // expired document is absent from find and aggregation alike.
    if !ttl_defs.is_empty() {
        rows.retain(|row| !hidden_by_ttl(&ttl_defs, row, now));
    }
    if !scan.predicates.is_empty() {
        let mut kept = Vec::with_capacity(rows.len());
        for row in rows {
            let mut keep = true;
            for predicate in &scan.predicates {
                if !eval_predicate(predicate, &row)? {
                    keep = false;
                    break;
                }
            }
            if keep {
                kept.push(row);
            }
        }
        rows = kept;
    }
    Ok(rows)
}

/// The index the lowered plan's first scan would use, if any. `explain` reads
/// this so the reported stage is the access path the scan actually takes.
pub fn plan_index_choice(plan: &RelationalPlan, catalog: &SharedCatalog) -> Option<String> {
    fn leftmost_scan(node: &RelationalNode) -> Option<&ScanNode> {
        match node {
            RelationalNode::Scan(scan) => Some(scan),
            RelationalNode::Filter(node) => leftmost_scan(&node.input),
            RelationalNode::Project(node) => leftmost_scan(&node.input),
            RelationalNode::Sort(node) => leftmost_scan(&node.input),
            RelationalNode::Limit(node) => leftmost_scan(&node.input),
            RelationalNode::Aggregate(node) => leftmost_scan(&node.input),
            RelationalNode::ArrayJoin(node) => leftmost_scan(&node.input),
            RelationalNode::Join(node) => leftmost_scan(&node.left),
            _ => None,
        }
    }
    let scan = leftmost_scan(&plan.root)?;
    let crate::columnar_ir::TableSource::User { database, table } = &scan.source else {
        return None;
    };
    let cat = catalog.read().unwrap_or_else(|e| e.into_inner());
    let defs = index_defs(&cat, database, table);
    let equalities = equality_constraints(&scan.predicates);
    choose_index(&defs, &equalities).map(|(def, _)| def.name)
}

fn project_rows(
    project: &ProjectNode,
    catalog: &SharedCatalog,
    settings: &BTreeMap<String, String>,
) -> Result<Vec<Document>, ExecError> {
    let input = eval_node(&project.input, catalog, settings)?;
    // Exclusion projection carries the dropped paths in the plan settings; an
    // empty item list means "copy the row, then drop those paths".
    let excluded: Vec<String> = settings
        .get("mdb.projection.exclude")
        .map(|s| {
            s.split(',')
                .filter(|p| !p.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let keep_all = settings
        .get("mdb.projection.keep_all")
        .map(|value| value == "1" || value == "true")
        .unwrap_or(false);
    let mut out = Vec::with_capacity(input.len());
    for row in input {
        out.push(project_one(row, &project.items, &excluded, keep_all)?);
    }
    Ok(out)
}

fn identity_projection(items: &[Projection], excluded: &[String]) -> bool {
    items.is_empty() && excluded.is_empty()
}

/// Project one document with the plan's projection items and settings.
fn project_one(
    mut row: Document,
    items: &[Projection],
    excluded: &[String],
    keep_all: bool,
) -> Result<Document, ExecError> {
    if items.is_empty() {
        for path in excluded {
            remove_path(&mut row, path);
        }
        return Ok(row);
    }
    // `$addFields`: keep the input row and set the computed paths on it.
    let mut projected = if keep_all { row.clone() } else { Document::new() };
    for item in items {
        let value = eval_expr(&item.expr, &row)?;
        let name = match &item.alias {
            Some(alias) => alias.clone(),
            None => match &item.expr {
                Expr::Column(column) => column.name.clone(),
                _ => continue,
            },
        };
        if let Some(value) = value {
            insert_path(&mut projected, &name, value);
        }
    }
    Ok(projected)
}

fn sort_rows(
    sort: &SortNode,
    catalog: &SharedCatalog,
    settings: &BTreeMap<String, String>,
) -> Result<Vec<Document>, ExecError> {
    let mut rows = eval_node(&sort.input, catalog, settings)?;
    let mut keyed: Vec<(Vec<Bson>, Document)> = Vec::with_capacity(rows.len());
    for row in rows.drain(..) {
        let mut keys = Vec::with_capacity(sort.keys.len());
        for key in &sort.keys {
            keys.push(eval_expr(&key.expr, &row)?.unwrap_or(Bson::Null));
        }
        keyed.push((keys, row));
    }
    keyed.sort_by(|a, b| {
        for (index, key) in sort.keys.iter().enumerate() {
            let cmp = compare_bson(&a.0[index], &b.0[index]);
            if cmp != Ordering::Equal {
                return if key.descending { cmp.reverse() } else { cmp };
            }
        }
        Ordering::Equal
    });
    let mut rows: Vec<Document> = keyed.into_iter().map(|(_, row)| row).collect();
    let offset = sort.offset as usize;
    if offset > 0 {
        rows = rows.into_iter().skip(offset).collect();
    }
    if let Some(limit) = sort.limit {
        rows.truncate(limit as usize);
    }
    Ok(rows)
}

fn aggregate_rows(
    aggregate: &AggregateNode,
    catalog: &SharedCatalog,
    settings: &BTreeMap<String, String>,
) -> Result<Vec<Document>, ExecError> {
    let input = eval_node(&aggregate.input, catalog, settings)?;
    let mut groups: Vec<(Vec<Bson>, Vec<Accumulator>)> = Vec::new();
    for row in input {
        let key: Vec<Bson> = aggregate
            .group_by
            .iter()
            .map(|expr| Ok(eval_expr(expr, &row)?.unwrap_or(Bson::Null)))
            .collect::<Result<Vec<_>, ExecError>>()?;
        let position = match groups
            .iter()
            .position(|(existing, _)| cmp_keys(existing, &key) == Ordering::Equal)
        {
            Some(index) => index,
            None => {
                groups.push((
                    key,
                    aggregate
                        .aggregates
                        .iter()
                        .map(|call| Accumulator::new(&call.function))
                        .collect(),
                ));
                groups.len() - 1
            }
        };
        for (index, call) in aggregate.aggregates.iter().enumerate() {
            let value = match call.args.first() {
                Some(arg) => eval_expr(arg, &row)?,
                None => Some(Bson::Null),
            };
            groups[position].1[index].apply(value);
        }
    }
    // A global aggregate with no input still yields one row (MongoDB `$group`
    // over an empty collection produces no documents; `$count` also produces
    // none, so an empty group list is returned as-is).
    let mut out = Vec::with_capacity(groups.len());
    for (key, states) in groups {
        let mut row = Document::new();
        for item in &aggregate.outputs {
            let value = eval_group_output(&item.expr, &key, &states)?;
            let name = match &item.alias {
                Some(alias) => alias.clone(),
                None => match &item.expr {
                    Expr::Column(column) => column.name.clone(),
                    _ => continue,
                },
            };
            insert_path(&mut row, &name, value);
        }
        if let Some(having) = &aggregate.having {
            if !eval_predicate(having, &row)? {
                continue;
            }
        }
        out.push(row);
    }
    if aggregate.distinct {
        let mut seen = Vec::new();
        out.retain(|row| {
            let bytes = bson_value_bytes(&Bson::Document(row.clone()));
            if seen.contains(&bytes) {
                false
            } else {
                seen.push(bytes);
                true
            }
        });
    }
    Ok(out)
}

fn cmp_keys(a: &[Bson], b: &[Bson]) -> Ordering {
    for (x, y) in a.iter().zip(b.iter()) {
        let cmp = compare_bson(x, y);
        if cmp != Ordering::Equal {
            return cmp;
        }
    }
    a.len().cmp(&b.len())
}

fn eval_group_output(
    expr: &Expr,
    keys: &[Bson],
    states: &[Accumulator],
) -> Result<Bson, ExecError> {
    Ok(match expr {
        Expr::GroupKey(index) => keys.get(*index as usize).cloned().unwrap_or(Bson::Null),
        Expr::AggregateRef(index) => states
            .get(*index as usize)
            .map(Accumulator::finish)
            .unwrap_or(Bson::Null),
        Expr::Literal(value) => literal_to_bson(value)?,
        Expr::Unary { op, expr } => match op {
            UnaryOp::Not => Bson::Boolean(!truthy(&eval_group_output(expr, keys, states)?)),
            UnaryOp::Neg => match eval_group_output(expr, keys, states)? {
                Bson::Int32(v) => Bson::Int32(-v),
                Bson::Int64(v) => Bson::Int64(-v),
                Bson::Double(v) => Bson::Double(-v),
                _ => Bson::Null,
            },
        },
        Expr::Binary { op, left, right } => {
            let l = Some(eval_group_output(left, keys, states)?);
            let r = Some(eval_group_output(right, keys, states)?);
            Bson::Boolean(eval_binary(*op, l.as_ref(), r.as_ref()))
        }
        other => {
            return Err(ExecError::NotSupported(format!(
                "document_scan:group_output:{other:?}"
            )))
        }
    })
}

#[derive(Debug, Clone)]
enum Accumulator {
    Count(u64),
    Sum(f64),
    Avg { total: f64, count: u64 },
    Min(Option<Bson>),
    Max(Option<Bson>),
    First(Option<Bson>),
    Last(Option<Bson>),
    Push(Vec<Bson>),
    AddToSet(Vec<Bson>),
}

impl Accumulator {
    fn new(function: &str) -> Self {
        match function.to_ascii_lowercase().as_str() {
            "count" => Self::Count(0),
            "sum" => Self::Sum(0.0),
            "avg" => Self::Avg {
                total: 0.0,
                count: 0,
            },
            "min" => Self::Min(None),
            "max" => Self::Max(None),
            "first" => Self::First(None),
            "last" => Self::Last(None),
            "push" => Self::Push(Vec::new()),
            "add_to_set" | "addtoset" => Self::AddToSet(Vec::new()),
            _ => Self::First(None),
        }
    }

    fn apply(&mut self, value: Option<Bson>) {
        match self {
            Self::Count(n) => *n += 1,
            Self::Sum(total) => {
                if let Some(number) = value.as_ref().and_then(as_f64) {
                    *total += number;
                }
            }
            Self::Avg { total, count } => {
                if let Some(number) = value.as_ref().and_then(as_f64) {
                    *total += number;
                    *count += 1;
                }
            }
            Self::Min(current) => {
                if let Some(value) = value {
                    if current
                        .as_ref()
                        .map(|c| compare_bson(&value, c) == Ordering::Less)
                        .unwrap_or(true)
                    {
                        *current = Some(value);
                    }
                }
            }
            Self::Max(current) => {
                if let Some(value) = value {
                    if current
                        .as_ref()
                        .map(|c| compare_bson(&value, c) == Ordering::Greater)
                        .unwrap_or(true)
                    {
                        *current = Some(value);
                    }
                }
            }
            Self::First(current) => {
                if current.is_none() {
                    *current = Some(value.unwrap_or(Bson::Null));
                }
            }
            Self::Last(current) => *current = Some(value.unwrap_or(Bson::Null)),
            Self::Push(items) => items.push(value.unwrap_or(Bson::Null)),
            Self::AddToSet(items) => {
                let value = value.unwrap_or(Bson::Null);
                if !items.iter().any(|existing| compare_bson(existing, &value) == Ordering::Equal) {
                    items.push(value);
                }
            }
        }
    }

    fn finish(&self) -> Bson {
        match self {
            Self::Count(n) => Bson::Int64(*n as i64),
            Self::Sum(total) => Bson::Double(*total),
            Self::Avg { total, count } => {
                if *count == 0 {
                    Bson::Null
                } else {
                    Bson::Double(*total / *count as f64)
                }
            }
            Self::Min(value) | Self::Max(value) | Self::First(value) | Self::Last(value) => {
                value.clone().unwrap_or(Bson::Null)
            }
            Self::Push(items) | Self::AddToSet(items) => Bson::Array(items.clone()),
        }
    }
}

fn as_f64(value: &Bson) -> Option<f64> {
    match as_number(value) {
        Some(Number::Int(v)) => Some(v as f64),
        Some(Number::Float(v)) => Some(v),
        None => None,
    }
}

fn join_rows(
    join: &JoinNode,
    catalog: &SharedCatalog,
    settings: &BTreeMap<String, String>,
) -> Result<Vec<Document>, ExecError> {
    let left = eval_node(&join.left, catalog, settings)?;
    let right = eval_node(&join.right, catalog, settings)?;
    // `$lookup` keeps its matches in one array field instead of merging them.
    // The pipeline's Nth `$lookup` lowers to a join whose left subtree holds N
    // nested joins, so this index is stable regardless of stage order.
    let as_field = settings
        .get(&format!("mdb.lookup.{}.as", count_joins(&join.left)))
        .cloned();
    let mut out = Vec::new();
    for l in &left {
        let mut matches = Vec::new();
        for r in &right {
            let equal = join.on.iter().all(|(lk, rk)| {
                let lv = resolve_path(l, &lk.name);
                let rv = resolve_path(r, &rk.name);
                values_equal(lv, rv)
            });
            if equal {
                matches.push(r.clone());
            }
        }
        if let Some(as_field) = &as_field {
            if matches.is_empty() {
                if matches!(join.kind, crate::request::JoinKind::Left) {
                    let mut copy = l.clone();
                    insert_path(&mut copy, as_field, Bson::Array(Vec::new()));
                    out.push(copy);
                }
                continue;
            }
            let values = matches.into_iter().map(Bson::Document).collect();
            let mut copy = l.clone();
            insert_path(&mut copy, as_field, Bson::Array(values));
            out.push(copy);
            continue;
        }
        if matches.is_empty() && matches!(join.kind, crate::request::JoinKind::Left) {
            out.push(l.clone());
            continue;
        }
        for r in matches {
            let mut merged = l.clone();
            for (key, value) in &r {
                merged.insert(key.clone(), value.clone());
            }
            out.push(merged);
        }
    }
    Ok(out)
}

fn count_joins(node: &RelationalNode) -> usize {
    match node {
        RelationalNode::Join(join) => 1 + count_joins(&join.left) + count_joins(&join.right),
        RelationalNode::Filter(node) => count_joins(&node.input),
        RelationalNode::Project(node) => count_joins(&node.input),
        RelationalNode::Sort(node) => count_joins(&node.input),
        RelationalNode::Limit(node) => count_joins(&node.input),
        RelationalNode::Aggregate(node) => count_joins(&node.input),
        RelationalNode::ArrayJoin(node) => count_joins(&node.input),
        _ => 0,
    }
}

fn array_join_rows(
    join: &ArrayJoinNode,
    catalog: &SharedCatalog,
    settings: &BTreeMap<String, String>,
) -> Result<Vec<Document>, ExecError> {
    let input = eval_node(&join.input, catalog, settings)?;
    let mut out = Vec::new();
    for row in input {
        let mut expanded = Vec::new();
        for item in &join.items {
            let value = eval_expr(&item.expr, &row)?.unwrap_or(Bson::Null);
            let elements = match value {
                Bson::Array(items) => items,
                // Default MongoDB `$unwind` drops null/missing/non-array.
                _ => Vec::new(),
            };
            expanded.push(elements);
        }
        let width = expanded.iter().map(Vec::len).max().unwrap_or(0);
        if width == 0 {
            if join.left {
                out.push(row.clone());
            }
            continue;
        }
        for index in 0..width {
            let mut copy = row.clone();
            for (position, item) in join.items.iter().enumerate() {
                let element = expanded[position].get(index).cloned().unwrap_or(Bson::Null);
                if let Some(target) = item.target {
                    let _ = target;
                }
                if let Some(name) = joined_field_name(item) {
                    insert_path(&mut copy, name, element);
                }
            }
            out.push(copy);
        }
    }
    Ok(out)
}

fn joined_field_name(item: &crate::relational::ArrayJoinItem) -> Option<&str> {
    item.alias_name.as_deref().or(match &item.expr {
        Expr::Column(column) => Some(column.name.as_str()),
        _ => None,
    })
}

// ---------------------------------------------------------------------------
// Path mutation (projection exclusion, `$unwind`)
// ---------------------------------------------------------------------------

fn insert_path(doc: &mut Document, path: &str, value: Bson) {
    let segments: Vec<&str> = path.split('.').collect();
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
    let entry = doc
        .entry((*first).to_string())
        .or_insert_with(|| Bson::Document(Document::new()));
    if let Bson::Document(inner) = entry {
        insert_segments(inner, rest, value);
    }
}

fn remove_path(doc: &mut Document, path: &str) {
    let segments: Vec<&str> = path.split('.').collect();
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
    if let Some(Bson::Document(inner)) = doc.get_mut(*first) {
        remove_segments(inner, rest);
    }
}

// ---------------------------------------------------------------------------
// Plan detection and the engine seam
// ---------------------------------------------------------------------------

/// Collect the user tables a node tree reads, without following catalog
/// metadata. `TableSource::System` is not a user container and never counts.
fn collect_user_sources(node: &RelationalNode, out: &mut Vec<(String, String)>) {
    match node {
        RelationalNode::Scan(scan) => {
            if let crate::columnar_ir::TableSource::User { database, table } = &scan.source {
                out.push((database.clone(), table.clone()));
            }
        }
        RelationalNode::Filter(n) => collect_user_sources(&n.input, out),
        RelationalNode::Project(n) => collect_user_sources(&n.input, out),
        RelationalNode::Sort(n) => collect_user_sources(&n.input, out),
        RelationalNode::Limit(n) => collect_user_sources(&n.input, out),
        RelationalNode::Aggregate(n) => collect_user_sources(&n.input, out),
        RelationalNode::Window(n) => collect_user_sources(&n.input, out),
        RelationalNode::ArrayJoin(n) => collect_user_sources(&n.input, out),
        RelationalNode::Join(n) => {
            collect_user_sources(&n.left, out);
            collect_user_sources(&n.right, out);
        }
        RelationalNode::SetOp(n) => {
            for input in &n.inputs {
                collect_user_sources(input, out);
            }
        }
        _ => {}
    }
}

/// Whether this plan is a pure document-store read: every user source resolves
/// to an `L3Model::DocumentStore` container. An unresolved container (or a
/// plan with no user source at all) is false, so the existing columnar path
/// keeps its behavior.
pub fn plan_is_document_store(plan: &RelationalPlan, catalog: &SharedCatalog) -> bool {
    let mut sources = Vec::new();
    collect_user_sources(&plan.root, &mut sources);
    if sources.is_empty() {
        return false;
    }
    let cat = catalog.read().unwrap_or_else(|e| e.into_inner());
    sources.iter().all(|(namespace, name)| {
        cat.describe(namespace, name)
            .map(|container| container.model == spacestorage_types::L3Model::DocumentStore)
            .unwrap_or(false)
    })
}

/// The columnar-shaped seam kept for `execute_relational_typed`.
///
/// A document result is a sequence of BSON documents, which has no columnar
/// encoding that preserves its bytes. The engine therefore dispatches document
/// plans to [`execute_document_rows`] (through
/// `PlannerEngine::execute_document_plan`) and never to `ColumnarOps`; asking
/// this function for a `ColumnarResult` is an honest refusal, not a silently
/// truncated batch.
pub fn execute_document_scan(
    _namespace: &str,
    _session: &str,
    _protocol: &str,
    _plan: &RelationalPlan,
    _options: &crate::options::QueryOptions,
    _cancel: &crate::cancel::CancelToken,
) -> Result<ColumnarResult, ExecError> {
    Err(ExecError::NotSupported(
        "document_scan:columnar_result_not_supported".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relational::{Projection, ScanNode, SortKey};
    use std::sync::{Arc, RwLock};
    use spacestorage_types::{ContainerCatalog, L3Model, StorageModeChoice};

    fn catalog_with(docs: &[Document]) -> SharedCatalog {
        let mut cat = ContainerCatalog::complete_product();
        let id = cat
            .create(
                "app",
                "docs",
                L3Model::DocumentStore,
                false,
                None,
                StorageModeChoice::Persistent,
            )
            .unwrap();
        for doc in docs {
            let id_value = doc.get("_id").cloned().unwrap_or(Bson::Null);
            let key = key_for(&id_value);
            cat.put(id, &key, doc.to_vec().unwrap()).unwrap();
        }
        Arc::new(RwLock::new(cat))
    }

    fn key_for(id: &Bson) -> String {
        match id {
            Bson::String(text) if !text.contains('\0') && !text.starts_with("mdb1:") => text.clone(),
            other => format!("mdb1:{}", hex(&bson_value_bytes(other))),
        }
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn scan_plan(namespace: &str, table: &str) -> RelationalPlan {
        RelationalPlan {
            ir_version: 1,
            namespace: namespace.into(),
            database: None,
            table: table.into(),
            root: RelationalNode::Scan(ScanNode {
                source: crate::columnar_ir::TableSource::User {
                    database: namespace.into(),
                    table: table.into(),
                },
                projection: Vec::new(),
                alias: None,
                final_state: false,
                predicates: Vec::new(),
                sample: None,
            }),
            read_consistency: crate::columnar_ir::ReadConsistency::Local,
            settings: BTreeMap::new(),
        }
    }

    fn column(name: &str) -> Expr {
        Expr::Column(crate::relational::ColumnRef {
            relation: None,
            name: name.into(),
            ordinal: 0,
        })
    }

    fn bson_literal(value: Bson) -> Expr {
        Expr::Literal(LiteralValue::Bson(bson_value_bytes(&value)))
    }

    #[test]
    fn numeric_values_compare_across_types_and_nan_sorts_first() {
        assert_eq!(compare_bson(&Bson::Int32(1), &Bson::Double(1.0)), Ordering::Equal);
        assert_eq!(compare_bson(&Bson::Int64(2), &Bson::Int32(1)), Ordering::Greater);
        assert_eq!(
            compare_bson(&Bson::Double(f64::NAN), &Bson::Double(f64::NAN)),
            Ordering::Equal
        );
        assert_eq!(
            compare_bson(&Bson::Double(f64::NAN), &Bson::Int32(0)),
            Ordering::Less
        );
    }

    #[test]
    fn class_precedence_matches_the_data_model() {
        let order = [
            Bson::MinKey,
            Bson::Null,
            Bson::Int32(0),
            Bson::String("a".into()),
            Bson::Document(Document::new()),
            Bson::Array(vec![]),
            Bson::Binary(bson::Binary {
                subtype: bson::spec::BinarySubtype::Generic,
                bytes: vec![],
            }),
            Bson::ObjectId(bson::oid::ObjectId::new()),
            Bson::Boolean(false),
            Bson::DateTime(bson::DateTime::from_millis(0)),
            Bson::Timestamp(bson::Timestamp { time: 0, increment: 0 }),
            Bson::RegularExpression(bson::Regex {
                pattern: "".try_into().unwrap(),
                options: "".try_into().unwrap(),
            }),
            Bson::JavaScriptCode(String::new()),
            Bson::JavaScriptCodeWithScope(bson::JavaScriptCodeWithScope {
                code: String::new(),
                scope: Document::new(),
            }),
            Bson::MaxKey,
        ];
        for pair in order.windows(2) {
            assert_eq!(compare_bson(&pair[0], &pair[1]), Ordering::Less);
        }
    }

    #[test]
    fn sorted_skip_unbounded_find_page_accepts_bounded_top_k_window() {
        let catalog = catalog_with(&[
            bson::doc! {"_id": "a", "n": 0},
            bson::doc! {"_id": "b", "n": 1},
            bson::doc! {"_id": "c", "n": 2},
            bson::doc! {"_id": "d", "n": 3},
            bson::doc! {"_id": "e", "n": 4},
        ]);
        let mut plan = scan_plan("app", "docs");
        plan.root = RelationalNode::Limit(LimitNode {
            input: Box::new(RelationalNode::Sort(SortNode {
                input: Box::new(plan.root),
                keys: vec![SortKey {
                    expr: column("n"),
                    descending: false,
                }],
                limit: None,
                offset: 0,
                with_ties: false,
            })),
            limit: u64::MAX,
            offset: 2,
        });
        const BATCH: usize = 2;
        assert!(can_execute_find_page(&plan, BATCH));
        let page = execute_find_first_page(&plan, &catalog, BATCH, u64::MAX).unwrap();
        assert_eq!(page.rows.len(), BATCH);
        assert_eq!(page.rows[0].get_i32("n").unwrap(), 2);
        assert_eq!(page.rows[1].get_i32("n").unwrap(), 3);
        assert!(page.continuation.is_some(), "more sorted rows remain after skip");
    }

    #[test]
    fn filter_projects_sorts_and_limits() {
        let catalog = catalog_with(&[
            bson::doc! {"_id": "a", "n": 3, "tag": "x"},
            bson::doc! {"_id": "b", "n": 1, "tag": "y"},
            bson::doc! {"_id": "c", "n": 2, "tag": "x"},
        ]);
        let mut plan = scan_plan("app", "docs");
        plan.root = RelationalNode::Limit(LimitNode {
            input: Box::new(RelationalNode::Sort(SortNode {
                input: Box::new(RelationalNode::Filter(FilterNode {
                    input: Box::new(plan.root),
                    predicate: Expr::Binary {
                        op: BinaryOp::Gt,
                        left: Box::new(column("n")),
                        right: Box::new(bson_literal(Bson::Int32(1))),
                    },
                })),
                keys: vec![SortKey {
                    expr: column("n"),
                    descending: false,
                }],
                limit: None,
                offset: 0,
                with_ties: false,
            })),
            limit: 2,
            offset: 1,
        });
        let rows = execute_document_rows(&plan, &catalog).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get_str("_id").unwrap(), "a");
    }

    #[test]
    fn mdb_calls_evaluate_on_the_current_row() {
        let doc = bson::doc! {
            "_id": 1,
            "a": [1, 2, 3],
            "b": "Hello",
            "c": {"x": 1},
        };
        let exists = Expr::Call {
            function: "mdb_exists".into(),
            args: vec![column("c"), Expr::Literal(LiteralValue::Bool(true))],
            domain: spacestorage_types::ValueDomain::Bool,
        };
        assert!(eval_predicate(&exists, &doc).unwrap());

        let size = Expr::Call {
            function: "mdb_size".into(),
            args: vec![column("a"), bson_literal(Bson::Int32(3))],
            domain: spacestorage_types::ValueDomain::Bool,
        };
        assert!(eval_predicate(&size, &doc).unwrap());

        let regex = Expr::Call {
            function: "mdb_regex".into(),
            args: vec![
                column("b"),
                bson_literal(Bson::String("^hel".into())),
                bson_literal(Bson::String("i".into())),
            ],
            domain: spacestorage_types::ValueDomain::Bool,
        };
        assert!(eval_predicate(&regex, &doc).unwrap());

        let elem = Expr::Call {
            function: "mdb_elem_match".into(),
            args: vec![
                column("a"),
                Expr::Binary {
                    op: BinaryOp::Gt,
                    left: Box::new(column("")),
                    right: Box::new(bson_literal(Bson::Int32(2))),
                },
            ],
            domain: spacestorage_types::ValueDomain::Bool,
        };
        // Anything object-valued matches nothing here; a document array does.
        assert!(!eval_predicate(&elem, &doc).unwrap());
    }

    #[test]
    fn sparse_document_from_raw_omits_unreferenced_payload() {
        let raw = bson::doc! {
            "_id": "row",
            "value": bson::Binary {
                subtype: bson::spec::BinarySubtype::Generic,
                bytes: vec![0u8; 256 * 1024],
            },
        };
        let mut paths = BTreeSet::new();
        paths.insert("_id".into());
        let sparse = sparse_document_from_raw(&raw.to_vec().unwrap(), &paths).unwrap();
        assert_eq!(sparse.get_str("_id").unwrap(), "row");
        assert!(sparse.get("value").is_none());
    }

    #[test]
    fn group_accumulators_run_over_documents() {
        let catalog = catalog_with(&[
            bson::doc! {"_id": "a", "g": "x", "n": 1},
            bson::doc! {"_id": "b", "g": "x", "n": 2},
            bson::doc! {"_id": "c", "g": "y", "n": 5},
        ]);
        let base = scan_plan("app", "docs");
        let plan = RelationalPlan {
            root: RelationalNode::Aggregate(AggregateNode {
                input: Box::new(base.root),
                group_by: vec![column("g")],
                aggregates: vec![
                    crate::relational::AggregateCall {
                        function: "sum".into(),
                        args: vec![column("n")],
                        distinct: false,
                        alias: None,
                        limit: None,
                        output_state: false,
                    },
                    crate::relational::AggregateCall {
                        function: "push".into(),
                        args: vec![column("n")],
                        distinct: false,
                        alias: None,
                        limit: None,
                        output_state: false,
                    },
                ],
                outputs: vec![
                    Projection {
                        expr: Expr::GroupKey(0),
                        alias: Some("_id".into()),
                    },
                    Projection {
                        expr: Expr::AggregateRef(0),
                        alias: Some("total".into()),
                    },
                    Projection {
                        expr: Expr::AggregateRef(1),
                        alias: Some("all".into()),
                    },
                ],
                having: None,
                sets: crate::relational::GroupSets::None,
                with_totals: false,
                distinct: false,
            }),
            ..base
        };
        let mut rows = execute_document_rows(&plan, &catalog).unwrap();
        rows.sort_by(|a, b| a.get_str("_id").unwrap().cmp(b.get_str("_id").unwrap()));
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].get_f64("total").unwrap(), 3.0);
        assert_eq!(rows[0].get_array("all").unwrap().len(), 2);
    }

    #[test]
    fn document_plan_detection_follows_the_catalog_model() {
        let mut cat = ContainerCatalog::complete_product();
        let id = cat
            .create(
                "app",
                "docs",
                L3Model::DocumentStore,
                false,
                None,
                StorageModeChoice::Persistent,
            )
            .unwrap();
        cat.put(id, "k", b"v".to_vec()).unwrap();
        let catalog: SharedCatalog = Arc::new(RwLock::new(cat));

        assert!(plan_is_document_store(
            &scan_plan("app", "docs"),
            &catalog
        ));
        assert!(!plan_is_document_store(
            &scan_plan("app", "missing"),
            &catalog
        ));
    }

    #[test]
    fn order_keys_are_order_preserving_and_direction_aware() {
        let ascending = IndexDef {
            name: "a_1".into(),
            key: vec![("a".into(), false)],
            unique: false,
            expire_after_seconds: None,
        };
        let key = |def: &IndexDef, doc: Document| order_keys(def, &doc).remove(0);
        let one = key(&ascending, bson::doc! {"a": 1i32});
        let two = key(&ascending, bson::doc! {"a": 2i32});
        let one_double = key(&ascending, bson::doc! {"a": 1.0f64});
        assert!(one < two);
        assert_eq!(one, one_double, "1 and 1.0 share an order key");
        // Missing sorts with null, below any value.
        assert!(key(&ascending, bson::doc! {}) < one);
        assert!("z" > "a");

        let descending = IndexDef {
            key: vec![("a".into(), true)],
            ..ascending.clone()
        };
        assert!(key(&descending, bson::doc! {"a": 2i32}) < key(&descending, bson::doc! {"a": 1i32}));

        let compound = IndexDef {
            name: "a_1_b_-1".into(),
            key: vec![("a".into(), false), ("b".into(), true)],
            unique: false,
            expire_after_seconds: None,
        };
        let equalities = vec![("a".into(), Bson::Int32(1))];
        assert_eq!(equality_prefix(&compound, &equalities), Some(1));
        let prefix = prefix_order_key(&compound, &equalities, 1);
        let full = order_keys(&compound, &bson::doc! {"a": 1i32, "b": 5i32}).remove(0);
        assert!(full.starts_with(&prefix));
        assert!(choose_index(&[compound], &equalities).is_some());
    }

    #[test]
    fn multikey_indexes_make_one_entry_per_element() {
        let def = IndexDef {
            name: "tags_1".into(),
            key: vec![("tags".into(), false)],
            unique: false,
            expire_after_seconds: None,
        };
        let keys = order_keys(&def, &bson::doc! {"tags": ["b", "a"]});
        assert_eq!(keys.len(), 2);
        assert!(keys[0] > keys[1], "stored element order is kept, not sorted");
    }

    #[test]
    fn ttl_hides_expired_documents_and_sweeps_them() {
        let mut cat = ContainerCatalog::complete_product();
        let id = cat
            .create(
                "app",
                "docs",
                L3Model::DocumentStore,
                false,
                None,
                StorageModeChoice::Persistent,
            )
            .unwrap();
        let sidecar = cat
            .create(
                "app",
                "__mdb.idx.docs",
                L3Model::KvStore,
                false,
                None,
                StorageModeChoice::Persistent,
            )
            .unwrap();
        let def = bson::doc! {
            "name": "when_1",
            "key": {"when": 1i32},
            "expireAfterSeconds": 1i64,
        };
        cat.put(sidecar, "__def/when_1", def.to_vec().unwrap())
            .unwrap();
        let old = bson::doc! {"_id": "old", "when": bson::DateTime::from_millis(1_000)};
        let fresh = bson::doc! {"_id": "fresh", "when": bson::DateTime::from_millis(9_000_000)};
        cat.put(id, "old", old.to_vec().unwrap()).unwrap();
        cat.put(id, "fresh", fresh.to_vec().unwrap()).unwrap();
        assert!(doc_hidden_by_ttl(&cat, "app", "docs", &old, 5_000));
        assert!(!doc_hidden_by_ttl(&cat, "app", "docs", &fresh, 5_000));
        let removed = sweep_expired(&mut cat, 5_000);
        assert_eq!(removed, 1);
        assert!(!cat.exists(id, "old").unwrap());
        assert!(cat.exists(id, "fresh").unwrap());
    }
}
