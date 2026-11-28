//! Filter tree + leaf operators + index fallback (020 T053–T055; FR-061–FR-064).
//!
//! The returned id set MUST equal the in-memory boolean ground truth for the
//! same predicate (FR-062). Payload field indexes accelerate a leaf by scoping
//! it to the forward-indexed values; a leaf whose field has no index (or whose
//! operator the kind cannot answer) falls back to a full scan and the query
//! reports `index_used=false` (FR-064).

use crate::error::VectorError;
use crate::lifecycle::PointStore;
use crate::model::payload::resolve_path;
use crate::model::point::Point;
use crate::payload_index::PayloadIndexRegistry;
use serde_json::Value;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

/// A `match` mode; the mode must fit the field kind (FR-061).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchMode {
    /// Exact value equality.
    Value,
    /// Full-text: every query token must be present.
    Text,
    /// Full-text: any query token present.
    TextAny,
    /// Full-text: the query token sequence appears consecutively.
    Phrase,
    /// String prefix.
    Prefix,
    /// String substring.
    Substring,
    /// Field equals any of the supplied values.
    Any,
    /// Field equals none of the supplied values.
    Except,
}

/// One leaf operator (FR-061/FR-063).
#[derive(Debug, Clone, PartialEq)]
pub enum FilterLeaf {
    Match {
        mode: MatchMode,
        field: String,
        value: Value,
    },
    Range {
        field: String,
        gt: Option<Value>,
        gte: Option<Value>,
        lt: Option<Value>,
        lte: Option<Value>,
    },
    GeoBoundingBox {
        field: String,
        top_left: [f64; 2],
        bottom_right: [f64; 2],
    },
    GeoRadius {
        field: String,
        center: [f64; 2],
        radius: f64,
    },
    GeoPolygon {
        field: String,
        exterior: Vec<[f64; 2]>,
        interiors: Vec<Vec<[f64; 2]>>,
    },
    ValuesCount {
        field: String,
        gt: Option<u64>,
        gte: Option<u64>,
        lt: Option<u64>,
        lte: Option<u64>,
    },
    IsEmpty { field: String },
    IsNull { field: String },
    HasId { ids: Vec<String> },
    HasVector { vector_name: String },
    Nested {
        path: String,
        conditions: Box<Filter>,
    },
    Slice { offset: usize, limit: usize },
}

impl FilterLeaf {
    /// The payload field this leaf targets, if it is a field-scoped leaf.
    pub fn field(&self) -> Option<&str> {
        match self {
            Self::Match { field, .. }
            | Self::Range { field, .. }
            | Self::GeoBoundingBox { field, .. }
            | Self::GeoRadius { field, .. }
            | Self::GeoPolygon { field, .. }
            | Self::ValuesCount { field, .. }
            | Self::IsEmpty { field }
            | Self::IsNull { field } => Some(field),
            Self::HasId { .. } | Self::HasVector { .. } | Self::Nested { .. } | Self::Slice { .. } => {
                None
            }
        }
    }

    /// `match(value=…)`.
    pub fn match_value(field: &str, value: impl Into<Value>) -> Self {
        Self::Match {
            mode: MatchMode::Value,
            field: field.to_string(),
            value: value.into(),
        }
    }

    /// `match(text=…)` — every token must be present.
    pub fn match_text(field: &str, text: &str) -> Self {
        Self::Match {
            mode: MatchMode::Text,
            field: field.to_string(),
            value: Value::String(text.to_string()),
        }
    }

    /// `match(text_any=…)` — any token present.
    pub fn match_text_any(field: &str, text: &str) -> Self {
        Self::Match {
            mode: MatchMode::TextAny,
            field: field.to_string(),
            value: Value::String(text.to_string()),
        }
    }

    /// `match(phrase=…)` — the token sequence appears consecutively.
    pub fn match_phrase(field: &str, text: &str) -> Self {
        Self::Match {
            mode: MatchMode::Phrase,
            field: field.to_string(),
            value: Value::String(text.to_string()),
        }
    }

    /// `match(prefix=…)`.
    pub fn match_prefix(field: &str, prefix: &str) -> Self {
        Self::Match {
            mode: MatchMode::Prefix,
            field: field.to_string(),
            value: Value::String(prefix.to_string()),
        }
    }

    /// `match(substring=…)`.
    pub fn match_substring(field: &str, substring: &str) -> Self {
        Self::Match {
            mode: MatchMode::Substring,
            field: field.to_string(),
            value: Value::String(substring.to_string()),
        }
    }

    /// `match(any=…)`.
    pub fn match_any(field: &str, values: Vec<Value>) -> Self {
        Self::Match {
            mode: MatchMode::Any,
            field: field.to_string(),
            value: Value::Array(values),
        }
    }

    /// `match(except=…)`.
    pub fn match_except(field: &str, values: Vec<Value>) -> Self {
        Self::Match {
            mode: MatchMode::Except,
            field: field.to_string(),
            value: Value::Array(values),
        }
    }

    /// `range(gt/gte/lt/lte)`.
    pub fn range(
        field: &str,
        gt: Option<Value>,
        gte: Option<Value>,
        lt: Option<Value>,
        lte: Option<Value>,
    ) -> Self {
        Self::Range {
            field: field.to_string(),
            gt,
            gte,
            lt,
            lte,
        }
    }

    /// `geo_bounding_box`.
    pub fn geo_bounding_box(field: &str, top_left: [f64; 2], bottom_right: [f64; 2]) -> Self {
        Self::GeoBoundingBox {
            field: field.to_string(),
            top_left,
            bottom_right,
        }
    }

    /// `geo_radius` (metres).
    pub fn geo_radius(field: &str, center: [f64; 2], radius: f64) -> Self {
        Self::GeoRadius {
            field: field.to_string(),
            center,
            radius,
        }
    }

    /// `geo_polygon` (exterior + holes).
    pub fn geo_polygon(
        field: &str,
        exterior: Vec<[f64; 2]>,
        interiors: Vec<Vec<[f64; 2]>>,
    ) -> Self {
        Self::GeoPolygon {
            field: field.to_string(),
            exterior,
            interiors,
        }
    }

    /// `values_count` range.
    pub fn values_count(
        field: &str,
        gt: Option<u64>,
        gte: Option<u64>,
        lt: Option<u64>,
        lte: Option<u64>,
    ) -> Self {
        Self::ValuesCount {
            field: field.to_string(),
            gt,
            gte,
            lt,
            lte,
        }
    }

    /// `is_empty`.
    pub fn is_empty(field: &str) -> Self {
        Self::IsEmpty {
            field: field.to_string(),
        }
    }

    /// `is_null`.
    pub fn is_null(field: &str) -> Self {
        Self::IsNull {
            field: field.to_string(),
        }
    }

    /// `has_id`.
    pub fn has_id(ids: Vec<String>) -> Self {
        Self::HasId { ids }
    }

    /// `has_vector`.
    pub fn has_vector(vector_name: &str) -> Self {
        Self::HasVector {
            vector_name: vector_name.to_string(),
        }
    }

    /// `nested` — the conditions must hold within one nested object (FR-063).
    pub fn nested(path: &str, conditions: Filter) -> Self {
        Self::Nested {
            path: path.to_string(),
            conditions: Box::new(conditions),
        }
    }

    /// `slice(offset, limit)`.
    pub fn slice(offset: usize, limit: usize) -> Self {
        Self::Slice { offset, limit }
    }
}

/// The boolean predicate tree (FR-061/FR-062).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Filter {
    pub must: Vec<Filter>,
    pub should: Vec<Filter>,
    pub must_not: Vec<Filter>,
    pub min_should: Option<u32>,
    pub leaf: Option<FilterLeaf>,
}

impl Filter {
    /// An empty filter (matches everything).
    pub fn new() -> Self {
        Self::default()
    }

    /// A filter with a single leaf.
    pub fn leaf(leaf: FilterLeaf) -> Self {
        Self {
            leaf: Some(leaf),
            ..Default::default()
        }
    }

    /// AND a clause.
    pub fn must(mut self, filter: Filter) -> Self {
        self.must.push(filter);
        self
    }

    /// OR a clause.
    pub fn should(mut self, filter: Filter) -> Self {
        self.should.push(filter);
        self
    }

    /// NOT a clause.
    pub fn must_not(mut self, filter: Filter) -> Self {
        self.must_not.push(filter);
        self
    }

    /// The minimum number of `should` clauses that must match.
    pub fn with_min_should(mut self, n: u32) -> Self {
        self.min_should = Some(n);
        self
    }

    /// Whether this filter carries any clause at all.
    pub fn is_empty(&self) -> bool {
        self.must.is_empty()
            && self.should.is_empty()
            && self.must_not.is_empty()
            && self.leaf.is_none()
    }

    /// The payload fields this filter's field-scoped leaves target, recursively
    /// (used by the strict-mode filter rule, FR-091).
    pub fn fields(&self) -> Vec<String> {
        let mut out = Vec::new();
        self.collect_fields(&mut out);
        out
    }

    fn collect_fields(&self, out: &mut Vec<String>) {
        if let Some(leaf) = &self.leaf {
            if let Some(field) = leaf.field() {
                out.push(field.to_string());
            }
            if let FilterLeaf::Nested { conditions, .. } = leaf {
                conditions.collect_fields(out);
            }
        }
        for clause in self.must.iter().chain(&self.should).chain(&self.must_not) {
            clause.collect_fields(out);
        }
    }

    /// Pointwise boolean evaluation (FR-062). `slice` is a positional modifier
    /// and is predicate-neutral here.
    pub fn matches(&self, ctx: &EvalCtx<'_>) -> bool {
        if let Some(leaf) = &self.leaf {
            if !leaf_matches(leaf, ctx) {
                return false;
            }
        }
        for clause in &self.must {
            if !clause.matches(ctx) {
                return false;
            }
        }
        if !self.should.is_empty() {
            let min = self.min_should.unwrap_or(1) as usize;
            let count = self.should.iter().filter(|c| c.matches(ctx)).count();
            if count < min {
                return false;
            }
        }
        for clause in &self.must_not {
            if clause.matches(ctx) {
                return false;
            }
        }
        true
    }
}

/// Parse the canonical filter shape (used by the dispatch seam, FR-061). The
/// top-level `must`/`should`/`must_not`/`min_should`/`leaf` keys mirror the
/// data-model; a bare leaf key (`match`, `range`, …) is also accepted.
impl Filter {
    pub fn from_value(value: &Value) -> Result<Filter, VectorError> {
        let object = value.as_object().ok_or_else(invalid_filter)?;
        let mut filter = Filter::new();
        if let Some(v) = object.get("must") {
            filter.must = filter_clauses(v)?;
        }
        if let Some(v) = object.get("should") {
            filter.should = filter_clauses(v)?;
        }
        if let Some(v) = object.get("must_not") {
            filter.must_not = filter_clauses(v)?;
        }
        if let Some(v) = object.get("min_should") {
            filter.min_should = v.as_u64().map(|n| n as u32);
        }
        if let Some(v) = object.get("leaf") {
            filter.leaf = Some(leaf_from_value(v)?);
        }
        if filter.leaf.is_none() {
            for key in LEAF_KEYS {
                if let Some(body) = object.get(key) {
                    filter.leaf = Some(leaf_from_key(key, body)?);
                    break;
                }
            }
        }
        Ok(filter)
    }
}

const LEAF_KEYS: [&str; 12] = [
    "match",
    "range",
    "geo_bounding_box",
    "geo_radius",
    "geo_polygon",
    "values_count",
    "is_empty",
    "is_null",
    "has_id",
    "has_vector",
    "nested",
    "slice",
];

fn invalid_filter() -> VectorError {
    VectorError::InvalidParameter {
        parameter: "filter",
        detail: "filter must be an object".into(),
    }
}

fn invalid_field() -> VectorError {
    VectorError::InvalidParameter {
        parameter: "field",
        detail: "leaf needs a field path".into(),
    }
}

fn filter_clauses(value: &Value) -> Result<Vec<Filter>, VectorError> {
    let items = value
        .as_array()
        .ok_or_else(invalid_filter)?;
    items.iter().map(Filter::from_value).collect()
}

fn leaf_from_value(value: &Value) -> Result<FilterLeaf, VectorError> {
    let object = value.as_object().ok_or_else(invalid_filter)?;
    let (key, body) = object.iter().next().ok_or_else(invalid_filter)?;
    leaf_from_key(key, body)
}

fn as_pair(value: &Value) -> Option<[f64; 2]> {
    let array = value.as_array()?;
    if array.len() != 2 {
        return None;
    }
    Some([array[0].as_f64()?, array[1].as_f64()?])
}

fn as_pairs(value: &Value) -> Vec<[f64; 2]> {
    value
        .as_array()
        .map(|items| items.iter().filter_map(as_pair).collect())
        .unwrap_or_default()
}

fn field_of(body: &Value) -> Result<String, VectorError> {
    if let Some(field) = body.as_str() {
        return Ok(field.to_string());
    }
    body.get("field")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(invalid_field)
}

fn leaf_from_key(key: &str, body: &Value) -> Result<FilterLeaf, VectorError> {
    Ok(match key {
        "match" => {
            let mode = match body.get("mode").and_then(Value::as_str).unwrap_or("value") {
                "value" => MatchMode::Value,
                "text" => MatchMode::Text,
                "text_any" => MatchMode::TextAny,
                "phrase" => MatchMode::Phrase,
                "prefix" => MatchMode::Prefix,
                "substring" => MatchMode::Substring,
                "any" => MatchMode::Any,
                "except" => MatchMode::Except,
                other => {
                    return Err(VectorError::InvalidParameter {
                        parameter: "mode",
                        detail: format!("unknown match mode {other}"),
                    })
                }
            };
            FilterLeaf::Match {
                mode,
                field: field_of(body)?,
                value: body.get("value").cloned().unwrap_or(Value::Null),
            }
        }
        "range" => FilterLeaf::range(
            &field_of(body)?,
            body.get("gt").cloned(),
            body.get("gte").cloned(),
            body.get("lt").cloned(),
            body.get("lte").cloned(),
        ),
        "geo_bounding_box" => FilterLeaf::geo_bounding_box(
            &field_of(body)?,
            body.get("top_left").and_then(as_pair).ok_or_else(invalid_filter)?,
            body.get("bottom_right")
                .and_then(as_pair)
                .ok_or_else(invalid_filter)?,
        ),
        "geo_radius" => FilterLeaf::geo_radius(
            &field_of(body)?,
            body.get("center").and_then(as_pair).ok_or_else(invalid_filter)?,
            body.get("radius").and_then(Value::as_f64).ok_or_else(invalid_filter)?,
        ),
        "geo_polygon" => FilterLeaf::geo_polygon(
            &field_of(body)?,
            body.get("exterior").map(as_pairs).unwrap_or_default(),
            body.get("interiors")
                .and_then(Value::as_array)
                .map(|rings| rings.iter().map(as_pairs).collect())
                .unwrap_or_default(),
        ),
        "values_count" => FilterLeaf::values_count(
            &field_of(body)?,
            body.get("gt").and_then(Value::as_u64),
            body.get("gte").and_then(Value::as_u64),
            body.get("lt").and_then(Value::as_u64),
            body.get("lte").and_then(Value::as_u64),
        ),
        "is_empty" => FilterLeaf::is_empty(&field_of(body)?),
        "is_null" => FilterLeaf::is_null(&field_of(body)?),
        "has_id" => FilterLeaf::has_id(
            body.as_array()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
        ),
        "has_vector" => FilterLeaf::has_vector(
            body.get("vector_name")
                .and_then(Value::as_str)
                .or_else(|| body.as_str())
                .ok_or_else(invalid_filter)?,
        ),
        "nested" => FilterLeaf::nested(
            body.get("path").and_then(Value::as_str).ok_or_else(invalid_filter)?,
            Filter::from_value(body.get("conditions").ok_or_else(invalid_filter)?)?,
        ),
        "slice" => FilterLeaf::slice(
            body.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize,
            body.get("limit").and_then(Value::as_u64).unwrap_or(usize::MAX as u64) as usize,
        ),
        other => {
            return Err(VectorError::InvalidParameter {
                parameter: "filter",
                detail: format!("unknown leaf operator {other}"),
            })
        }
    })
}

/// The evaluation context: the point identity, its payload, and the named
/// vectors it carries (the latter two are needed by `has_vector`).
pub struct EvalCtx<'a> {
    pub id: &'a str,
    pub payload: Option<&'a Value>,
    pub vectors: &'a BTreeMap<String, Vec<f32>>,
}

impl<'a> EvalCtx<'a> {
    /// The context for a stored point.
    pub fn for_point(point: &'a Point) -> Self {
        Self {
            id: &point.id,
            payload: point.payload.as_ref(),
            vectors: &point.vectors,
        }
    }
}

/// Evaluate a leaf against a context (FR-061/FR-063).
pub fn leaf_matches(leaf: &FilterLeaf, ctx: &EvalCtx<'_>) -> bool {
    match leaf {
        FilterLeaf::Match { mode, field, value } => match_mode(*mode, field, value, ctx),
        FilterLeaf::Range {
            field,
            gt,
            gte,
            lt,
            lte,
        } => range_matches(field, gt, gte, lt, lte, ctx),
        FilterLeaf::GeoBoundingBox {
            field,
            top_left,
            bottom_right,
        } => geo_points(ctx.payload, field).iter().any(|p| {
            let lon_lo = top_left[0].min(bottom_right[0]);
            let lon_hi = top_left[0].max(bottom_right[0]);
            let lat_lo = bottom_right[1].min(top_left[1]);
            let lat_hi = bottom_right[1].max(top_left[1]);
            p[0] >= lon_lo && p[0] <= lon_hi && p[1] >= lat_lo && p[1] <= lat_hi
        }),
        FilterLeaf::GeoRadius {
            field,
            center,
            radius,
        } => geo_points(ctx.payload, field)
            .iter()
            .any(|p| haversine(center, p) <= *radius),
        FilterLeaf::GeoPolygon {
            field,
            exterior,
            interiors,
        } => geo_points(ctx.payload, field).iter().any(|p| {
            point_in_polygon(p, exterior) && !interiors.iter().any(|h| point_in_polygon(p, h))
        }),
        FilterLeaf::ValuesCount {
            field,
            gt,
            gte,
            lt,
            lte,
        } => {
            let count = scalar_values(ctx.payload, field).len() as u64;
            count_ok(count, *gt, *gte, *lt, *lte)
        }
        FilterLeaf::IsEmpty { field } => field_is_empty(ctx.payload, field),
        FilterLeaf::IsNull { field } => matches!(
            ctx.payload.and_then(|p| resolve_path(p, field)),
            Some(Value::Null)
        ),
        FilterLeaf::HasId { ids } => ids.iter().any(|id| id == ctx.id),
        FilterLeaf::HasVector { vector_name } => ctx.vectors.contains_key(vector_name),
        FilterLeaf::Nested { path, conditions } => {
            let Some(Value::Array(items)) =
                ctx.payload.and_then(|p| resolve_path(p, path))
            else {
                return false;
            };
            let empty = BTreeMap::new();
            items.iter().any(|item| {
                conditions.matches(&EvalCtx {
                    id: ctx.id,
                    payload: Some(item),
                    vectors: &empty,
                })
            })
        }
        // A slice is a positional modifier, not a predicate.
        FilterLeaf::Slice { .. } => true,
    }
}

/// The ids in `store` matching `filter`, plus whether a payload index answered
/// every leaf (FR-064). With no filter the set is every point and `index_used`
/// is `true` (nothing fell back).
pub fn matching_ids(
    filter: &Filter,
    registry: &PayloadIndexRegistry,
    store: &PointStore,
) -> (BTreeSet<String>, bool) {
    let universe: BTreeSet<String> = store.iter().map(|p| p.id.clone()).collect();
    eval(filter, registry, store, &universe)
}

fn eval(
    filter: &Filter,
    registry: &PayloadIndexRegistry,
    store: &PointStore,
    universe: &BTreeSet<String>,
) -> (BTreeSet<String>, bool) {
    if let Some(FilterLeaf::Slice { offset, limit }) = &filter.leaf {
        let mut inner = filter.clone();
        inner.leaf = None;
        let (ids, used) = eval(&inner, registry, store, universe);
        let sliced: BTreeSet<String> = ids.into_iter().skip(*offset).take(*limit).collect();
        return (sliced, used);
    }

    let mut used = true;
    let mut result = universe.clone();

    if let Some(leaf) = &filter.leaf {
        let (ids, leaf_used) = eval_leaf(leaf, registry, store, &result);
        result = result.intersection(&ids).cloned().collect();
        used &= leaf_used;
    }

    for clause in &filter.must {
        let (ids, clause_used) = eval(clause, registry, store, &result);
        result = ids;
        used &= clause_used;
    }

    if !filter.should.is_empty() {
        let min = filter.min_should.unwrap_or(1) as usize;
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for clause in &filter.should {
            let (ids, clause_used) = eval(clause, registry, store, &result);
            used &= clause_used;
            for id in ids {
                *counts.entry(id).or_default() += 1;
            }
        }
        let ok: BTreeSet<String> = counts
            .into_iter()
            .filter(|(_, count)| *count >= min)
            .map(|(id, _)| id)
            .collect();
        result = result.intersection(&ok).cloned().collect();
    }

    for clause in &filter.must_not {
        let (ids, clause_used) = eval(clause, registry, store, &result);
        used &= clause_used;
        result = result.difference(&ids).cloned().collect();
    }

    (result, used)
}

fn eval_leaf(
    leaf: &FilterLeaf,
    registry: &PayloadIndexRegistry,
    store: &PointStore,
    universe: &BTreeSet<String>,
) -> (BTreeSet<String>, bool) {
    // Identity predicates are answered from the point record, not a payload field.
    match leaf {
        FilterLeaf::HasId { ids } => {
            let set = universe
                .iter()
                .filter(|id| ids.iter().any(|want| want == *id))
                .cloned()
                .collect();
            return (set, true);
        }
        FilterLeaf::HasVector { vector_name } => {
            let set = universe
                .iter()
                .filter(|id| {
                    store
                        .get(id)
                        .map(|p| p.has_vector(vector_name))
                        .unwrap_or(false)
                })
                .cloned()
                .collect();
            return (set, true);
        }
        FilterLeaf::Nested { .. } => {
            let set = universe
                .iter()
                .filter(|id| {
                    store
                        .get(id)
                        .map(|p| leaf_matches(leaf, &EvalCtx::for_point(p)))
                        .unwrap_or(false)
                })
                .cloned()
                .collect();
            return (set, false);
        }
        _ => {}
    }

    if let Some(field) = leaf.field() {
        if let Some(index) = registry.get(field) {
            if let Some(matched) = index.query(leaf) {
                // Forward-only: union a fallback scan over the points the index
                // never covered (written before the index existed).
                let mut set = matched;
                for id in universe {
                    if index.is_covered(id) {
                        continue;
                    }
                    if store
                        .get(id)
                        .map(|p| leaf_matches(leaf, &EvalCtx::for_point(p)))
                        .unwrap_or(false)
                    {
                        set.insert(id.clone());
                    }
                }
                return (set, true);
            }
        }
    }

    let set = universe
        .iter()
        .filter(|id| {
            store
                .get(id)
                .map(|p| leaf_matches(leaf, &EvalCtx::for_point(p)))
                .unwrap_or(false)
        })
        .cloned()
        .collect();
    (set, false)
}

// --- leaf helpers -----------------------------------------------------------

fn scalar_values(payload: Option<&Value>, field: &str) -> Vec<Value> {
    match payload.and_then(|p| resolve_path(p, field)) {
        None => Vec::new(),
        Some(Value::Array(items)) => items.clone(),
        Some(v) => vec![v.clone()],
    }
}

fn field_tokens(values: &[Value]) -> Vec<String> {
    let mut tokens = Vec::new();
    for v in values {
        if let Some(s) = v.as_str() {
            tokens.extend(tokenize(s));
        }
    }
    tokens
}

fn match_mode(mode: MatchMode, field: &str, needle: &Value, ctx: &EvalCtx<'_>) -> bool {
    let values = scalar_values(ctx.payload, field);
    match mode {
        MatchMode::Value => values.iter().any(|v| value_eq(v, needle)),
        MatchMode::Any => {
            let needles = needle.as_array().cloned().unwrap_or_default();
            values
                .iter()
                .any(|v| needles.iter().any(|n| value_eq(v, n)))
        }
        MatchMode::Except => {
            let needles = needle.as_array().cloned().unwrap_or_default();
            !values
                .iter()
                .any(|v| needles.iter().any(|n| value_eq(v, n)))
        }
        MatchMode::Prefix => {
            let prefix = needle.as_str().unwrap_or("");
            values
                .iter()
                .any(|v| v.as_str().is_some_and(|s| s.starts_with(prefix)))
        }
        MatchMode::Substring => {
            let substring = needle.as_str().unwrap_or("");
            values
                .iter()
                .any(|v| v.as_str().is_some_and(|s| s.contains(substring)))
        }
        MatchMode::Text => {
            let query = tokenize(needle.as_str().unwrap_or(""));
            let field_tokens = field_tokens(&values);
            query.iter().all(|t| field_tokens.contains(t))
        }
        MatchMode::TextAny => {
            let query = tokenize(needle.as_str().unwrap_or(""));
            let field_tokens = field_tokens(&values);
            query.iter().any(|t| field_tokens.contains(t))
        }
        MatchMode::Phrase => {
            let query = tokenize(needle.as_str().unwrap_or(""));
            let field_tokens = field_tokens(&values);
            contains_subsequence(&field_tokens, &query)
        }
    }
}

fn range_matches(
    field: &str,
    gt: &Option<Value>,
    gte: &Option<Value>,
    lt: &Option<Value>,
    lte: &Option<Value>,
    ctx: &EvalCtx<'_>,
) -> bool {
    scalar_values(ctx.payload, field).iter().any(|value| {
        gt.as_ref().is_none_or(|b| compare(value, b) == Some(Ordering::Greater))
            && gte
                .as_ref()
                .is_none_or(|b| matches!(compare(value, b), Some(Ordering::Greater | Ordering::Equal)))
            && lt.as_ref().is_none_or(|b| compare(value, b) == Some(Ordering::Less))
            && lte
                .as_ref()
                .is_none_or(|b| matches!(compare(value, b), Some(Ordering::Less | Ordering::Equal)))
    })
}

fn count_ok(count: u64, gt: Option<u64>, gte: Option<u64>, lt: Option<u64>, lte: Option<u64>) -> bool {
    gt.is_none_or(|b| count > b)
        && gte.is_none_or(|b| count >= b)
        && lt.is_none_or(|b| count < b)
        && lte.is_none_or(|b| count <= b)
}

fn field_is_empty(payload: Option<&Value>, field: &str) -> bool {
    match payload.and_then(|p| resolve_path(p, field)) {
        None | Some(Value::Null) => true,
        Some(Value::Array(items)) => items.is_empty(),
        Some(Value::Object(map)) => map.is_empty(),
        Some(Value::String(s)) => s.is_empty(),
        _ => false,
    }
}

fn value_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => {
            x.as_f64().zip(y.as_f64()).is_some_and(|(x, y)| x == y)
        }
        _ => a == b,
    }
}

fn compare(a: &Value, b: &Value) -> Option<Ordering> {
    if let (Some(x), Some(y)) = (a.as_f64(), b.as_f64()) {
        return x.partial_cmp(&y);
    }
    if let (Some(x), Some(y)) = (a.as_str(), b.as_str()) {
        if let (Some(dx), Some(dy)) = (parse_datetime(x), parse_datetime(y)) {
            return dx.partial_cmp(&dy);
        }
        return Some(x.cmp(y));
    }
    // A number against a numeric string (or vice versa).
    match (a.as_f64(), b.as_f64()) {
        (Some(x), _) => b.as_str().and_then(|s| s.parse::<f64>().ok()).and_then(|y| x.partial_cmp(&y)),
        (_, Some(y)) => a.as_str().and_then(|s| s.parse::<f64>().ok()).and_then(|x| x.partial_cmp(&y)),
        _ => None,
    }
}

fn geo_points(payload: Option<&Value>, field: &str) -> Vec<[f64; 2]> {
    fn one(value: &Value) -> Option<[f64; 2]> {
        match value {
            Value::Object(map) => {
                let lon = map
                    .get("lon")
                    .or_else(|| map.get("lng"))
                    .and_then(Value::as_f64)?;
                let lat = map.get("lat").and_then(Value::as_f64)?;
                Some([lon, lat])
            }
            Value::Array(items) if items.len() == 2 => Some([
                items[0].as_f64()?,
                items[1].as_f64()?,
            ]),
            _ => None,
        }
    }
    match payload.and_then(|p| resolve_path(p, field)) {
        None => Vec::new(),
        Some(Value::Array(items)) => {
            // A bare `[lon, lat]` pair, or an array of geo objects/points.
            if items.len() == 2 && items.iter().all(|i| i.as_f64().is_some()) {
                vec![[
                    items[0].as_f64().expect("number"),
                    items[1].as_f64().expect("number"),
                ]]
            } else {
                items.iter().filter_map(one).collect()
            }
        }
        Some(value) => one(value).into_iter().collect(),
    }
}

fn haversine(a: &[f64; 2], b: &[f64; 2]) -> f64 {
    const EARTH_RADIUS_M: f64 = 6_371_000.0;
    let (lon1, lat1) = (a[0].to_radians(), a[1].to_radians());
    let (lon2, lat2) = (b[0].to_radians(), b[1].to_radians());
    let dlon = lon2 - lon1;
    let dlat = lat2 - lat1;
    let h = (dlat / 2.0).sin().powi(2) + lat1.cos() * lat2.cos() * (dlon / 2.0).sin().powi(2);
    2.0 * EARTH_RADIUS_M * h.sqrt().asin()
}

fn point_in_polygon(point: &[f64; 2], polygon: &[[f64; 2]]) -> bool {
    if polygon.len() < 3 {
        return false;
    }
    let (x, y) = (point[0], point[1]);
    let mut inside = false;
    let mut j = polygon.len() - 1;
    for i in 0..polygon.len() {
        let (xi, yi) = (polygon[i][0], polygon[i][1]);
        let (xj, yj) = (polygon[j][0], polygon[j][1]);
        if ((yi > y) != (yj > y)) && (x < (xj - xi) * (y - yi) / (yj - yi) + xi) {
            inside = !inside;
        }
        j = i;
    }
    inside
}

fn contains_subsequence(haystack: &[String], needle: &[String]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.len() > haystack.len() {
        return false;
    }
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// Lowercase, NFKC-normalised unicode word tokenisation (FR-074 spirit).
pub fn tokenize(text: &str) -> Vec<String> {
    use unicode_normalization::UnicodeNormalization;
    use unicode_segmentation::UnicodeSegmentation;
    let normalised: String = text.nfkc().collect::<String>().to_lowercase();
    normalised.unicode_words().map(str::to_string).collect()
}

/// Parse an RFC 3339 / date string to epoch seconds (UTC). A compact parser so
/// datetime ranges do not need an extra dependency.
pub fn parse_datetime(text: &str) -> Option<f64> {
    let text = text.trim();
    let (date, time) = match text.find('T') {
        Some(i) => (&text[..i], &text[i + 1..]),
        None => (text, ""),
    };
    let mut parts = date.split('-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: i64 = parts.next()?.parse().ok()?;
    let day: i64 = parts.next()?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let mut seconds = days_from_civil(year, month as u32, day as u32) as f64 * 86_400.0;
    if !time.is_empty() {
        let (clock, offset) = split_offset(time);
        let mut hms = clock.split(':');
        let h: f64 = hms.next().and_then(|x| x.parse().ok()).unwrap_or(0.0);
        let m: f64 = hms.next().and_then(|x| x.parse().ok()).unwrap_or(0.0);
        let s: f64 = hms.next().and_then(|x| x.parse().ok()).unwrap_or(0.0);
        seconds += h * 3600.0 + m * 60.0 + s - offset;
    }
    Some(seconds)
}

fn split_offset(time: &str) -> (&str, f64) {
    if let Some(stripped) = time.strip_suffix('Z') {
        return (stripped, 0.0);
    }
    if let Some(pos) = time.rfind(['+', '-']) {
        if pos > 0 {
            let (clock, offset) = time.split_at(pos);
            let sign = if offset.starts_with('-') { -1.0 } else { 1.0 };
            let mut hm = offset[1..].split(':');
            let h: f64 = hm.next().and_then(|x| x.parse().ok()).unwrap_or(0.0);
            let m: f64 = hm.next().and_then(|x| x.parse().ok()).unwrap_or(0.0);
            return (clock, sign * (h * 3600.0 + m * 60.0));
        }
    }
    (time, 0.0)
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_prime = ((month + 9) % 12) as i64;
    let day_of_year = (153 * month_prime + 2) / 5 + day as i64 - 1;
    let day_of_era =
        year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::point::Point;

    fn ctx<'a>(payload: &'a Value, vectors: &'a BTreeMap<String, Vec<f32>>) -> EvalCtx<'a> {
        EvalCtx {
            id: "p",
            payload: Some(payload),
            vectors,
        }
    }

    /// T049 (FR-061/FR-062): the full leaf set and the `must`/`should`/
    /// `must_not`/`min_should` composition semantics.
    #[test]
    fn full_leaf_set_and_composition_semantics() {
        let vectors = BTreeMap::new();
        let payload = serde_json::json!({
            "genre": "a",
            "n": 5,
            "tag": ["x", "y"],
            "text": "the quick brown fox",
            "loc": {"lon": 1.0, "lat": 2.0},
            "opt": null,
        });
        let c = ctx(&payload, &vectors);

        // match modes
        assert!(leaf_matches(&FilterLeaf::match_value("genre", "a"), &c));
        assert!(!leaf_matches(&FilterLeaf::match_value("genre", "b"), &c));
        assert!(leaf_matches(
            &FilterLeaf::match_any("tag", vec![serde_json::json!("z"), serde_json::json!("y")]),
            &c
        ));
        assert!(leaf_matches(
            &FilterLeaf::match_except("genre", vec![serde_json::json!("b")]),
            &c
        ));
        assert!(leaf_matches(&FilterLeaf::match_prefix("genre", "a"), &c));
        assert!(leaf_matches(&FilterLeaf::match_substring("text", "brown"), &c));
        assert!(leaf_matches(&FilterLeaf::match_text("text", "quick fox"), &c));
        assert!(!leaf_matches(&FilterLeaf::match_text("text", "quick zebra"), &c));
        assert!(leaf_matches(&FilterLeaf::match_text_any("text", "zebra fox"), &c));
        assert!(leaf_matches(&FilterLeaf::match_phrase("text", "quick brown"), &c));
        assert!(!leaf_matches(&FilterLeaf::match_phrase("text", "brown quick"), &c));

        // range in metric order
        assert!(leaf_matches(
            &FilterLeaf::range("n", Some(serde_json::json!(4)), None, None, None),
            &c
        ));
        assert!(!leaf_matches(
            &FilterLeaf::range("n", Some(serde_json::json!(5)), None, None, None),
            &c
        ));

        // geo
        assert!(leaf_matches(
            &FilterLeaf::geo_bounding_box("loc", [0.0, 3.0], [2.0, 1.0]),
            &c
        ));
        assert!(leaf_matches(&FilterLeaf::geo_radius("loc", [1.0, 2.0], 1.0), &c));
        assert!(leaf_matches(
            &FilterLeaf::geo_polygon(
                "loc",
                vec![[0.0, 0.0], [3.0, 0.0], [3.0, 4.0], [0.0, 4.0]],
                vec![]
            ),
            &c
        ));

        // emptiness / null / count
        assert!(leaf_matches(&FilterLeaf::is_null("opt"), &c));
        assert!(leaf_matches(&FilterLeaf::is_empty("missing"), &c));
        assert!(!leaf_matches(&FilterLeaf::is_empty("genre"), &c));
        assert!(leaf_matches(
            &FilterLeaf::values_count("tag", None, Some(2), None, None),
            &c
        ));
        assert!(!leaf_matches(
            &FilterLeaf::values_count("tag", None, Some(3), None, None),
            &c
        ));

        // has_id / has_vector / nested / slice
        assert!(leaf_matches(&FilterLeaf::has_id(vec!["p".into()]), &c));
        let mut with_vec = BTreeMap::new();
        with_vec.insert("dense".to_string(), vec![1.0]);
        assert!(leaf_matches(&FilterLeaf::has_vector("dense"), &ctx(&payload, &with_vec)));
        assert!(leaf_matches(&FilterLeaf::slice(0, 1), &c));
        let nested_payload = serde_json::json!({"dims": [{"k": "s", "v": 1}, {"k": "s", "v": 9}]});
        assert!(leaf_matches(
            &FilterLeaf::nested(
                "dims",
                Filter::new()
                    .must(Filter::leaf(FilterLeaf::match_value("k", "s")))
                    .must(Filter::leaf(FilterLeaf::range(
                        "v",
                        None,
                        Some(serde_json::json!(9)),
                        None,
                        None
                    )))
            ),
            &ctx(&nested_payload, &vectors)
        ));

        // composition
        let f = Filter::new()
            .must(Filter::leaf(FilterLeaf::match_value("genre", "a")))
            .must_not(Filter::leaf(FilterLeaf::match_value("n", 5)));
        assert!(!f.matches(&c), "must holds but must_not also matches");
        let f = Filter::new()
            .should(Filter::leaf(FilterLeaf::match_value("genre", "z")))
            .should(Filter::leaf(FilterLeaf::match_value("n", 5)));
        assert!(f.matches(&c));
        let f = Filter::new()
            .should(Filter::leaf(FilterLeaf::match_value("genre", "a")))
            .should(Filter::leaf(FilterLeaf::match_value("n", 5)))
            .with_min_should(2);
        assert!(f.matches(&c));
        let f = f.with_min_should(3);
        assert!(!f.matches(&c));
        assert!(
            Filter::new().matches(&c),
            "an empty filter matches everything"
        );
    }

    #[test]
    fn datetime_parser_reads_rfc3339() {
        assert_eq!(parse_datetime("1970-01-01T00:00:00Z"), Some(0.0));
        assert_eq!(parse_datetime("1970-01-02"), Some(86_400.0));
        assert_eq!(
            parse_datetime("2021-01-02T00:00:00Z"),
            parse_datetime("2021-01-01T00:00:00Z").map(|s| s + 86_400.0)
        );
    }

    #[test]
    fn point_matches_uses_the_stored_payload() {
        let mut point = Point::new("p1");
        point.payload = Some(serde_json::json!({"g": "a"}));
        let filter = Filter::leaf(FilterLeaf::match_value("g", "a"));
        assert!(filter.matches(&EvalCtx::for_point(&point)));
    }
}
