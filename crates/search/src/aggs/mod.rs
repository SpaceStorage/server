//! Aggregations — bucket, metric and pipeline analysis over real doc values
//! (`T051`/`T052`, `T087`–`T100`; `contracts/query-ast-v1.md` §7).
//!
//! One typed [`Aggregation`] tree is built by [`registry`] and executed here.
//! A bucket reads its key from `DV_ORD` (keyword) or `DV_SORTED` (numeric/date)
//! and never re-parses `_source` (`FR-OS-605`, `FR-OS-1707`); an aggregation on
//! a field without the required column is refused naming the field.
//!
//! Bucket aggregations produce [`BucketAgg`]; metric and `filter`/`filters`
//! results are [`AggOut::Value`]. Pipeline aggregations run after their
//! siblings and either replace a bucket list (`derivative`, `cumulative_sum`,
//! `moving_fn`), add a key inside each bucket (`bucket_script`) or drop buckets
//! (`bucket_selector`).

pub mod bucket;
pub mod date_histogram;
pub mod metric;
pub mod pipeline;
pub mod registry;
pub mod tdigest;
pub mod validate;

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::analysis::AnalyzerRegistry;
use crate::error::SearchError;
use crate::mapping::{FieldTypeId, IndexMapping};
use crate::store::SegmentSet;

pub use registry::{
    Aggregation, AggregationRegistry, BucketOrder, MetricKind, SUPPORTED, parse_aggregations,
};

use crate::query::ast::TermValue;
use crate::query::exec::{keyword_value, numeric_value};
use crate::query::Matched;

/// Everything one aggregation execution reads.
pub struct AggContext<'a> {
    pub set: &'a SegmentSet,
    pub mapping: &'a IndexMapping,
    pub registry: &'a AnalyzerRegistry,
    /// `search.max_buckets`: the execution also refuses to grow past this.
    pub max_buckets: usize,
}

/// One bucket of a bucket aggregation.
#[derive(Debug, Clone)]
pub struct BucketNode {
    pub key: Value,
    pub key_as_string: Option<Value>,
    pub doc_count: u64,
    /// The already-executed sub-aggregations.
    pub aggs: BTreeMap<String, AggOut>,
}

/// An ordered bucket list plus the envelope fields that belong to it.
#[derive(Debug, Clone)]
pub struct BucketAgg {
    pub buckets: Vec<BucketNode>,
    pub keyed: bool,
    pub sum_other_doc_count: Option<u64>,
    pub doc_count_error_upper_bound: Option<u64>,
    pub after_key: Option<Value>,
}

impl BucketAgg {
    pub fn new(buckets: Vec<BucketNode>) -> Self {
        Self {
            buckets,
            keyed: false,
            sum_other_doc_count: None,
            doc_count_error_upper_bound: None,
            after_key: None,
        }
    }
}

/// The result of one named aggregation.
#[derive(Debug, Clone)]
pub enum AggOut {
    /// A metric/`filter`/`missing` result, rendered as its inner object.
    Value(Value),
    /// A bucket list, rendered as `{"buckets": …}`.
    Bucket(BucketAgg),
}

impl AggOut {
    /// Render this aggregation's inner object (without its name).
    pub fn render(&self) -> Value {
        match self {
            Self::Value(value) => value.clone(),
            Self::Bucket(buckets) => render_bucket_agg(buckets),
        }
    }
}

fn render_bucket_agg(agg: &BucketAgg) -> Value {
    let mut out = Map::new();
    if agg.keyed {
        let mut map = Map::new();
        for node in &agg.buckets {
            map.insert(key_text(&node.key), render_bucket_node(node));
        }
        out.insert("buckets".into(), Value::Object(map));
    } else {
        out.insert(
            "buckets".into(),
            Value::Array(agg.buckets.iter().map(render_bucket_node).collect()),
        );
    }
    if let Some(count) = agg.sum_other_doc_count {
        out.insert("sum_other_doc_count".into(), Value::from(count));
    }
    if let Some(bound) = agg.doc_count_error_upper_bound {
        out.insert("doc_count_error_upper_bound".into(), Value::from(bound));
    }
    if let Some(after) = &agg.after_key {
        out.insert("after_key".into(), after.clone());
    }
    Value::Object(out)
}

fn render_bucket_node(node: &BucketNode) -> Value {
    let mut out = Map::new();
    out.insert("key".into(), node.key.clone());
    if let Some(text) = &node.key_as_string {
        out.insert("key_as_string".into(), text.clone());
    }
    out.insert("doc_count".into(), Value::from(node.doc_count));
    for (name, child) in &node.aggs {
        out.insert(name.clone(), child.render());
    }
    Value::Object(out)
}

/// The text rendering of a bucket key (used by keyed envelopes and ordering).
pub fn key_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// Execute every named aggregation over the matched documents and build the
/// `aggregations` block.
pub fn aggregate(
    set: &SegmentSet,
    mapping: &IndexMapping,
    registry: &AnalyzerRegistry,
    matched: &[Matched],
    aggs: &BTreeMap<String, Aggregation>,
    max_buckets: usize,
) -> Result<Value, SearchError> {
    let context = AggContext {
        set,
        mapping,
        registry,
        max_buckets,
    };
    let executed = run_aggs(&context, matched, aggs, 0)?;
    let mut out = Map::new();
    for (name, agg) in executed {
        out.insert(name, agg.render());
    }
    Ok(Value::Object(out))
}

/// Execute the non-pipeline aggregations, then apply the pipelines in place.
pub(crate) fn run_aggs(
    context: &AggContext<'_>,
    docs: &[Matched],
    aggs: &BTreeMap<String, Aggregation>,
    depth: usize,
) -> Result<BTreeMap<String, AggOut>, SearchError> {
    if depth > registry::MAX_DEPTH {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "aggregation nesting depth exceeds the {} level limit",
                registry::MAX_DEPTH
            ),
        });
    }
    let mut out = BTreeMap::new();
    for (name, agg) in aggs {
        if agg.is_pipeline() {
            continue;
        }
        let value = execute_one(context, docs, agg, depth)?;
        out.insert(name.clone(), value);
    }
    for (name, agg) in aggs {
        if let Aggregation::Pipeline(pipeline) = agg {
            // `bucket_script`/`bucket_selector` run across the parent bucket
            // list after the buckets exist; they are applied by
            // [`pipeline::apply_bucket_pipelines`], not inside one bucket.
            if matches!(
                pipeline.kind,
                registry::PipelineKind::BucketScript | registry::PipelineKind::BucketSelector
            ) {
                if depth == 0 {
                    return Err(SearchError::UnsupportedOperation {
                        clause: "buckets_path".into(),
                        detail: format!(
                            "the pipeline aggregation [{name}] must be nested inside a bucket \
                             aggregation; a top-level bucket_script/bucket_selector has no parent \
                             bucket list"
                        ),
                    });
                }
                continue;
            }
            pipeline::apply(name, pipeline, &mut out)?;
        }
    }
    Ok(out)
}

fn execute_one(
    context: &AggContext<'_>,
    docs: &[Matched],
    agg: &Aggregation,
    depth: usize,
) -> Result<AggOut, SearchError> {
    let mut out = execute_kind(context, docs, agg, depth)?;
    if let Some(sub) = agg.sub_aggs() {
        if let AggOut::Bucket(bucket) = &mut out {
            pipeline::apply_bucket_pipelines(sub, &mut bucket.buckets)?;
        }
    }
    Ok(out)
}

fn execute_kind(
    context: &AggContext<'_>,
    docs: &[Matched],
    agg: &Aggregation,
    depth: usize,
) -> Result<AggOut, SearchError> {
    match agg {
        Aggregation::Terms {
            field,
            size,
            shard_size,
            min_doc_count,
            order,
            missing,
            aggs,
        } => bucket::terms(
            context,
            docs,
            field,
            *size,
            *shard_size,
            *min_doc_count,
            order,
            missing.as_ref(),
            aggs,
            depth,
        ),
        Aggregation::DateHistogram {
            field,
            interval,
            time_zone,
            offset,
            min_doc_count,
            extended_bounds,
            missing,
            aggs,
        } => bucket::date_histogram(
            context,
            docs,
            field,
            *interval,
            *time_zone,
            *offset,
            *min_doc_count,
            *extended_bounds,
            missing.as_ref(),
            aggs,
            depth,
        ),
        Aggregation::Histogram {
            field,
            interval,
            offset,
            min_doc_count,
            extended_bounds,
            missing,
            aggs,
        } => bucket::histogram(
            context,
            docs,
            field,
            *interval,
            *offset,
            *min_doc_count,
            *extended_bounds,
            missing.as_ref(),
            aggs,
            depth,
        ),
        Aggregation::Range {
            field,
            ranges,
            keyed,
            missing,
            aggs,
        } => bucket::range(
            context, docs, field, ranges, *keyed, missing.as_ref(), aggs, depth,
        ),
        Aggregation::Filter { filter, aggs } => {
            bucket::filter(context, docs, filter, aggs, depth)
        }
        Aggregation::Filters {
            filters,
            other_bucket,
            other_bucket_key,
            keyed,
            aggs,
        } => bucket::filters(
            context,
            docs,
            filters,
            *other_bucket,
            other_bucket_key,
            *keyed,
            aggs,
            depth,
        ),
        Aggregation::Nested { path, .. } => Err(SearchError::UnsupportedOperation {
            clause: "nested".into(),
            detail: format!(
                "the nested aggregation on path [{path}] is not implemented: segments carry no \
                 nested-document scope and aggregations may not re-parse _source (FR-OS-605); \
                 see the capability matrix row OS-D7-001"
            ),
        }),
        Aggregation::ReverseNested { path, .. } => Err(SearchError::UnsupportedOperation {
            clause: "reverse_nested".into(),
            detail: format!(
                "the reverse_nested aggregation{} is not implemented: segments carry no \
                 nested-document scope; see the capability matrix row OS-D7-001",
                path.as_deref()
                    .map(|path| format!(" on path [{path}]"))
                    .unwrap_or_default()
            ),
        }),
        Aggregation::Missing {
            field,
            missing,
            aggs,
        } => bucket::missing(context, docs, field, missing.as_ref(), aggs, depth),
        Aggregation::Composite {
            sources,
            size,
            after,
            aggs,
        } => bucket::composite(context, docs, sources, *size, after.as_ref(), aggs, depth),
        Aggregation::Metric {
            kind,
            field,
            config,
        } => Ok(AggOut::Value(metric::run(
            context,
            docs,
            *kind,
            field.as_deref(),
            config,
        )?)),
        Aggregation::Pipeline(_) => unreachable!("pipelines are applied after siblings"),
    }
}

// ---------------------------------------------------------------------------
// Shared doc-value readers (every bucket and metric goes through these)
// ---------------------------------------------------------------------------

/// Resolve a field and refuse it by name when it has no usable doc values.
pub(crate) fn doc_value_field(
    context: &AggContext<'_>,
    field: &str,
    family: &str,
) -> Result<(String, FieldTypeId), SearchError> {
    let Some((effective, mapper)) = context.mapping.effective_field(field) else {
        return Err(SearchError::IllegalArgument {
            reason: format!("aggregation_execution_exception: field [{field}] is not mapped"),
        });
    };
    let ty = mapper.field_type;
    if !mapper.doc_values() {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "aggregation_execution_exception: field [{field}] of type [{ty}] has doc_values \
                 disabled, so the {family} aggregation cannot read it"
            ),
        });
    }
    let readable = matches!(ty, FieldTypeId::Keyword | FieldTypeId::Ip)
        || ty.is_numeric()
        || matches!(ty, FieldTypeId::Date | FieldTypeId::Boolean);
    if !readable {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "aggregation_execution_exception: field [{field}] of type [{ty}] has no doc \
                 values for a {family} aggregation"
            ),
        });
    }
    Ok((effective, ty))
}

pub(crate) fn is_keyword(ty: FieldTypeId) -> bool {
    matches!(ty, FieldTypeId::Keyword | FieldTypeId::Ip)
}

/// The keyword value of one matched document, or `None` when absent.
pub(crate) fn doc_keyword(
    context: &AggContext<'_>,
    effective: &str,
    doc: &Matched,
) -> Result<Option<String>, SearchError> {
    let Some(reader) = context.set.reader(doc.doc_ref.segment) else {
        return Ok(None);
    };
    let Some(field_id) = reader.field_id(effective) else {
        return Ok(None);
    };
    keyword_value(reader, field_id, doc.doc_ref.doc)
}

/// The numeric value of one matched document, or `None` when absent.
pub(crate) fn doc_numeric(
    context: &AggContext<'_>,
    effective: &str,
    ty: FieldTypeId,
    doc: &Matched,
) -> Result<Option<f64>, SearchError> {
    let Some(reader) = context.set.reader(doc.doc_ref.segment) else {
        return Ok(None);
    };
    let Some(field_id) = reader.field_id(effective) else {
        return Ok(None);
    };
    numeric_value(reader, field_id, ty, doc.doc_ref.doc)
}

/// A numeric JSON key, integer-shaped when the value has no fraction.
pub(crate) fn number_key(value: f64) -> (String, Value) {
    if value.fract() == 0.0 && value.abs() < 9.007_199_254_740_992e15 {
        let int = value as i64;
        (int.to_string(), Value::from(int))
    } else {
        let text = value.to_string();
        let json = serde_json::Number::from_f64(value)
            .map(Value::Number)
            .unwrap_or_else(|| Value::String(text.clone()));
        (text, json)
    }
}

/// A missing-value key for a typed field.
pub(crate) fn missing_key(ty: FieldTypeId, missing: &TermValue) -> (String, Value) {
    if is_keyword(ty) {
        let text = missing.as_text();
        (text.clone(), Value::String(text))
    } else {
        number_key(missing.as_number().unwrap_or(0.0))
    }
}

/// Refuse a bucket list that grew past `search.max_buckets`.
pub(crate) fn ensure_capacity(
    context: &AggContext<'_>,
    requested: usize,
) -> Result<(), SearchError> {
    if requested > context.max_buckets {
        return Err(SearchError::TooManyBuckets {
            limit: context.max_buckets,
            requested,
        });
    }
    Ok(())
}
