//! Bucket aggregations (`T087`/`T088`; `FR-OS-702`, `FR-OS-605`, `FR-OS-1707`).
//!
//! Every key is read from doc values (`DV_ORD` for keyword, `DV_SORTED` for
//! numeric/date); no bucket re-parses `_source`. Sub-aggregations execute over
//! the bucket's matched document set, so a nested bucket/metric sees exactly the
//! documents its parent kept.
//!
//! `nested`/`reverse_nested` are refused by name: a segment has no
//! nested-document scope section, and an aggregation may not reconstruct that
//! scope from `_source` (`FR-OS-605`). The refusal cites `OS-D7-001`.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};

use serde_json::{Map, Value};

use crate::error::SearchError;
use crate::mapping::FieldTypeId;

use super::date_histogram::{calendar_bucket_start, civil_from_days, days_from_civil, format_epoch_millis};
use super::metric::metric_number;
use super::registry::{
    Aggregation, BucketOrder, CalendarInterval, CompositeSource, DateInterval, RangeSpec,
};
use super::{
    AggContext, AggOut, BucketAgg, BucketNode, doc_keyword, doc_numeric, doc_value_field,
    ensure_capacity, is_keyword, missing_key, number_key, run_aggs,
};
use crate::query::ast::{QueryNode, TermValue};
use crate::query::exec::ExecContext;
use crate::query::Matched;

/// Execute one `terms` aggregation.
#[allow(clippy::too_many_arguments)]
pub fn terms(
    context: &AggContext<'_>,
    docs: &[Matched],
    field: &str,
    size: u32,
    shard_size: Option<u32>,
    min_doc_count: u32,
    order: &[BucketOrder],
    missing: Option<&TermValue>,
    aggs: &BTreeMap<String, Aggregation>,
    depth: usize,
) -> Result<AggOut, SearchError> {
    let (effective, ty) = doc_value_field(context, field, "terms")?;
    let _ = shard_size;
    let mut buckets: BTreeMap<String, (Value, Vec<Matched>)> = BTreeMap::new();
    let mut seen = 0u64;
    for doc in docs {
        let key = bucket_key(context, &effective, ty, doc, missing)?;
        let Some((text, value)) = key else {
            continue;
        };
        seen += 1;
        if !buckets.contains_key(&text) {
            ensure_capacity(context, buckets.len() + 1)?;
        }
        buckets
            .entry(text)
            .or_insert_with(|| (value, Vec::new()))
            .1
            .push(*doc);
    }

    let mut rows: Vec<(Value, Vec<Matched>)> = buckets
        .into_values()
        .filter(|(_, docs)| docs.len() as u64 >= u64::from(min_doc_count))
        .collect();

    // Sub-aggregations run before ordering so `order: {sub: "desc"}` sees real
    // values. Every bucket is bounded by `search.max_buckets`.
    let mut computed: Vec<(Value, u64, BTreeMap<String, AggOut>)> = Vec::with_capacity(rows.len());
    for (key, bucket_docs) in rows.drain(..) {
        let children = run_aggs(context, &bucket_docs, aggs, depth + 1)?;
        computed.push((key, bucket_docs.len() as u64, children));
    }
    computed.sort_by(|left, right| compare_buckets(&left.0, left.1, &left.2, &right.0, right.1, &right.2, order));

    let kept: u64 = computed.iter().take(size as usize).map(|(_, count, _)| *count).sum();
    let buckets = computed
        .into_iter()
        .take(size as usize)
        .map(|(key, doc_count, aggs)| BucketNode {
            key,
            key_as_string: None,
            doc_count,
            aggs,
        })
        .collect();

    let mut agg = BucketAgg::new(buckets);
    agg.sum_other_doc_count = Some(seen.saturating_sub(kept));
    agg.doc_count_error_upper_bound = Some(0);
    Ok(AggOut::Bucket(agg))
}

fn compare_buckets(
    left_key: &Value,
    left_count: u64,
    left_aggs: &BTreeMap<String, AggOut>,
    right_key: &Value,
    right_count: u64,
    right_aggs: &BTreeMap<String, AggOut>,
    order: &[BucketOrder],
) -> Ordering {
    for clause in order {
        let ordering = match clause {
            BucketOrder::CountAsc => left_count.cmp(&right_count),
            BucketOrder::CountDesc => right_count.cmp(&left_count),
            BucketOrder::KeyAsc => super::key_text(left_key).cmp(&super::key_text(right_key)),
            BucketOrder::KeyDesc => super::key_text(right_key).cmp(&super::key_text(left_key)),
            BucketOrder::SubAgg { path, desc } => {
                let left = sub_agg_number(left_aggs, path);
                let right = sub_agg_number(right_aggs, path);
                let ordering = match (left, right) {
                    (Some(left), Some(right)) => {
                        left.partial_cmp(&right).unwrap_or(Ordering::Equal)
                    }
                    (Some(_), None) => Ordering::Less,
                    (None, Some(_)) => Ordering::Greater,
                    (None, None) => Ordering::Equal,
                };
                if *desc {
                    ordering.reverse()
                } else {
                    ordering
                }
            }
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    Ordering::Equal
}

fn sub_agg_number(aggs: &BTreeMap<String, AggOut>, path: &[String]) -> Option<f64> {
    let (first, rest) = path.split_first()?;
    let mut current = aggs.get(first)?.render();
    for segment in rest {
        current = match &current {
            Value::Object(map) => map.get(segment)?.clone(),
            _ => return None,
        };
    }
    metric_number(&current)
}

fn bucket_key(
    context: &AggContext<'_>,
    effective: &str,
    ty: FieldTypeId,
    doc: &Matched,
    missing: Option<&TermValue>,
) -> Result<Option<(String, Value)>, SearchError> {
    let found = if is_keyword(ty) {
        doc_keyword(context, effective, doc)?.map(|text| (text.clone(), Value::String(text)))
    } else {
        doc_numeric(context, effective, ty, doc)?.map(number_key)
    };
    Ok(found.or_else(|| missing.map(|missing| missing_key(ty, missing))))
}

/// Execute one `date_histogram` aggregation.
#[allow(clippy::too_many_arguments)]
pub fn date_histogram(
    context: &AggContext<'_>,
    docs: &[Matched],
    field: &str,
    interval: DateInterval,
    time_zone: Option<i32>,
    offset: i64,
    min_doc_count: u32,
    extended_bounds: Option<(i64, i64)>,
    missing: Option<&TermValue>,
    aggs: &BTreeMap<String, Aggregation>,
    depth: usize,
) -> Result<AggOut, SearchError> {
    let (effective, ty) = doc_value_field(context, field, "date_histogram")?;
    if ty != FieldTypeId::Date {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "aggregation_execution_exception: field [{field}] is [{ty}], not date"
            ),
        });
    }
    let shift = i64::from(time_zone.unwrap_or(0)) * 60_000;
    let mut buckets: BTreeMap<i64, Vec<Matched>> = BTreeMap::new();
    for doc in docs {
        let value = match doc_numeric(context, &effective, ty, doc)? {
            Some(value) => Some(value),
            None => missing.and_then(TermValue::as_number),
        };
        let Some(value) = value else {
            continue;
        };
        let key = date_key(value as i64, interval, shift, offset);
        if !buckets.contains_key(&key) {
            ensure_capacity(context, buckets.len() + 1)?;
        }
        buckets.entry(key).or_default().push(*doc);
    }

    if let Some((min, max)) = extended_bounds {
        let mut key = date_key(min, interval, shift, offset);
        let end = date_key(max, interval, shift, offset);
        loop {
            if key > end {
                break;
            }
            if !buckets.contains_key(&key) {
                ensure_capacity(context, buckets.len() + 1)?;
                buckets.insert(key, Vec::new());
            }
            let next = next_date_key(key, interval, shift, offset);
            if next <= key {
                break;
            }
            key = next;
        }
    }

    let mut nodes = Vec::with_capacity(buckets.len());
    for (key, bucket_docs) in buckets {
        if bucket_docs.len() as u64 >= u64::from(min_doc_count) {
            let children = run_aggs(context, &bucket_docs, aggs, depth + 1)?;
            nodes.push(BucketNode {
                key: Value::from(key),
                key_as_string: Some(Value::String(format_epoch_millis(key + shift))),
                doc_count: bucket_docs.len() as u64,
                aggs: children,
            });
        }
    }
    Ok(AggOut::Bucket(BucketAgg::new(nodes)))
}

fn date_key(millis: i64, interval: DateInterval, shift: i64, offset: i64) -> i64 {
    let local = millis.saturating_add(shift);
    match interval {
        DateInterval::FixedMillis(fixed) => {
            let fixed = fixed.max(1);
            (local - offset).div_euclid(fixed) * fixed + offset - shift
        }
        DateInterval::Calendar(calendar) => {
            calendar_bucket_start(local - offset, calendar) + offset - shift
        }
    }
}

fn next_date_key(key: i64, interval: DateInterval, shift: i64, offset: i64) -> i64 {
    match interval {
        DateInterval::FixedMillis(fixed) => key.saturating_add(fixed.max(1)),
        DateInterval::Calendar(calendar) => {
            let local = key.saturating_add(shift) - offset;
            let next = next_calendar(local, calendar);
            next + offset - shift
        }
    }
}

fn next_calendar(local: i64, interval: CalendarInterval) -> i64 {
    match interval {
        CalendarInterval::Second => local + 1_000,
        CalendarInterval::Minute => local + 60_000,
        CalendarInterval::Hour => local + 3_600_000,
        CalendarInterval::Day => local + 86_400_000,
        CalendarInterval::Week => local + 7 * 86_400_000,
        CalendarInterval::Month | CalendarInterval::Quarter | CalendarInterval::Year => {
            let days = local.div_euclid(86_400_000);
            let (year, month, _) = civil_from_days(days);
            let (year, month) = match interval {
                CalendarInterval::Month => {
                    if month == 12 {
                        (year + 1, 1)
                    } else {
                        (year, month + 1)
                    }
                }
                CalendarInterval::Quarter => {
                    let next = ((month - 1) / 3 + 1) * 3 + 1;
                    if next > 12 {
                        (year + 1, 1)
                    } else {
                        (year, next)
                    }
                }
                _ => (year + 1, 1),
            };
            days_from_civil(year, month, 1) * 86_400_000
        }
    }
}

/// Execute one `histogram` aggregation.
#[allow(clippy::too_many_arguments)]
pub fn histogram(
    context: &AggContext<'_>,
    docs: &[Matched],
    field: &str,
    interval: f64,
    offset: f64,
    min_doc_count: u32,
    extended_bounds: Option<(f64, f64)>,
    missing: Option<&TermValue>,
    aggs: &BTreeMap<String, Aggregation>,
    depth: usize,
) -> Result<AggOut, SearchError> {
    let (effective, ty) = doc_value_field(context, field, "histogram")?;
    if is_keyword(ty) {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "aggregation_execution_exception: field [{field}] is a keyword field and has no \
                 numeric doc values for a histogram aggregation"
            ),
        });
    }
    if !(interval.is_finite() && interval > 0.0) {
        return Err(SearchError::IllegalArgument {
            reason: "[histogram.interval] must be a positive number".into(),
        });
    }
    let mut buckets: HashMap<String, (f64, Vec<Matched>)> = HashMap::new();
    for doc in docs {
        let value = match doc_numeric(context, &effective, ty, doc)? {
            Some(value) => Some(value),
            None => missing.and_then(TermValue::as_number),
        };
        let Some(value) = value else {
            continue;
        };
        let key = ((value - offset) / interval).floor() * interval + offset;
        let (text, _) = number_key(key);
        if !buckets.contains_key(&text) {
            ensure_capacity(context, buckets.len() + 1)?;
        }
        buckets.entry(text).or_insert_with(|| (key, Vec::new())).1.push(*doc);
    }
    if let Some((min, max)) = extended_bounds {
        let mut key = ((min - offset) / interval).floor() * interval + offset;
        let end = ((max - offset) / interval).floor() * interval + offset;
        let mut guard = 0usize;
        while key <= end && guard < context.max_buckets {
            let (text, _) = number_key(key);
            if !buckets.contains_key(&text) {
                ensure_capacity(context, buckets.len() + 1)?;
                buckets.insert(text, (key, Vec::new()));
            }
            key += interval;
            guard += 1;
        }
    }

    let mut rows: Vec<(f64, Vec<Matched>)> = buckets.into_values().collect();
    rows.sort_by(|left, right| left.0.partial_cmp(&right.0).unwrap_or(Ordering::Equal));
    let mut nodes = Vec::with_capacity(rows.len());
    for (key, bucket_docs) in rows {
        if bucket_docs.len() as u64 >= u64::from(min_doc_count) {
            let children = run_aggs(context, &bucket_docs, aggs, depth + 1)?;
            let (_, value) = number_key(key);
            nodes.push(BucketNode {
                key: value,
                key_as_string: None,
                doc_count: bucket_docs.len() as u64,
                aggs: children,
            });
        }
    }
    Ok(AggOut::Bucket(BucketAgg::new(nodes)))
}

/// Execute one `range` aggregation.
#[allow(clippy::too_many_arguments)]
pub fn range(
    context: &AggContext<'_>,
    docs: &[Matched],
    field: &str,
    ranges: &[RangeSpec],
    keyed: bool,
    missing: Option<&TermValue>,
    aggs: &BTreeMap<String, Aggregation>,
    depth: usize,
) -> Result<AggOut, SearchError> {
    let (effective, ty) = doc_value_field(context, field, "range")?;
    if is_keyword(ty) {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "aggregation_execution_exception: field [{field}] is a keyword field and has no \
                 numeric doc values for a range aggregation"
            ),
        });
    }
    let mut per_range: Vec<Vec<Matched>> = vec![Vec::new(); ranges.len()];
    for doc in docs {
        let value = match doc_numeric(context, &effective, ty, doc)? {
            Some(value) => Some(value),
            None => missing.and_then(TermValue::as_number),
        };
        let Some(value) = value else {
            continue;
        };
        for (index, spec) in ranges.iter().enumerate() {
            let above = spec.from.map(|from| value >= from).unwrap_or(true);
            let below = spec.to.map(|to| value < to).unwrap_or(true);
            if above && below {
                per_range[index].push(*doc);
            }
        }
    }
    let mut nodes = Vec::with_capacity(ranges.len());
    for (spec, bucket_docs) in ranges.iter().zip(per_range) {
        let children = run_aggs(context, &bucket_docs, aggs, depth + 1)?;
        nodes.push(BucketNode {
            key: Value::String(spec.key.clone()),
            key_as_string: Some(Value::String(spec.key.clone())),
            doc_count: bucket_docs.len() as u64,
            aggs: children,
        });
    }
    let mut agg = BucketAgg::new(nodes);
    agg.keyed = keyed;
    Ok(AggOut::Bucket(agg))
}

/// Execute one `filter` aggregation.
pub fn filter(
    context: &AggContext<'_>,
    docs: &[Matched],
    filter: &QueryNode,
    aggs: &BTreeMap<String, Aggregation>,
    depth: usize,
) -> Result<AggOut, SearchError> {
    let query = filter.lower_strings(context.mapping)?;
    let kept = apply_query(context, docs, &query)?;
    let children = run_aggs(context, &kept, aggs, depth + 1)?;
    let mut out = Map::new();
    out.insert("doc_count".into(), Value::from(kept.len() as u64));
    for (name, child) in children {
        out.insert(name, child.render());
    }
    Ok(AggOut::Value(Value::Object(out)))
}

/// Execute one `filters` aggregation.
#[allow(clippy::too_many_arguments)]
pub fn filters(
    context: &AggContext<'_>,
    docs: &[Matched],
    filters: &[(String, QueryNode)],
    other_bucket: bool,
    other_bucket_key: &str,
    keyed: bool,
    aggs: &BTreeMap<String, Aggregation>,
    depth: usize,
) -> Result<AggOut, SearchError> {
    let mut matched: Vec<Vec<Matched>> = Vec::with_capacity(filters.len());
    let mut covered: Vec<bool> = vec![false; docs.len()];
    for (_, node) in filters {
        let query = node.lower_strings(context.mapping)?;
        let mut kept = Vec::new();
        for (index, doc) in docs.iter().enumerate() {
            if let Some(score) = matches(context, &query, doc)? {
                covered[index] = true;
                let mut doc = *doc;
                doc.score = score;
                kept.push(doc);
            }
        }
        matched.push(kept);
    }
    let mut nodes = Vec::with_capacity(filters.len() + usize::from(other_bucket));
    for ((name, _), bucket_docs) in filters.iter().zip(matched) {
        let children = run_aggs(context, &bucket_docs, aggs, depth + 1)?;
        nodes.push(BucketNode {
            key: Value::String(name.clone()),
            key_as_string: Some(Value::String(name.clone())),
            doc_count: bucket_docs.len() as u64,
            aggs: children,
        });
    }
    if other_bucket {
        let other: Vec<Matched> = docs
            .iter()
            .enumerate()
            .filter(|(index, _)| !covered[*index])
            .map(|(_, doc)| *doc)
            .collect();
        let children = run_aggs(context, &other, aggs, depth + 1)?;
        nodes.push(BucketNode {
            key: Value::String(other_bucket_key.to_string()),
            key_as_string: Some(Value::String(other_bucket_key.to_string())),
            doc_count: other.len() as u64,
            aggs: children,
        });
    }
    let mut agg = BucketAgg::new(nodes);
    agg.keyed = keyed;
    Ok(AggOut::Bucket(agg))
}

/// Execute one `missing` aggregation.
pub fn missing(
    context: &AggContext<'_>,
    docs: &[Matched],
    field: &str,
    _missing: Option<&TermValue>,
    aggs: &BTreeMap<String, Aggregation>,
    depth: usize,
) -> Result<AggOut, SearchError> {
    let (effective, ty) = doc_value_field(context, field, "missing")?;
    let mut kept = Vec::new();
    for doc in docs {
        let present = if is_keyword(ty) {
            doc_keyword(context, &effective, doc)?.is_some()
        } else {
            doc_numeric(context, &effective, ty, doc)?.is_some()
        };
        if !present {
            kept.push(*doc);
        }
    }
    let children = run_aggs(context, &kept, aggs, depth + 1)?;
    let mut out = Map::new();
    out.insert("doc_count".into(), Value::from(kept.len() as u64));
    for (name, child) in children {
        out.insert(name, child.render());
    }
    Ok(AggOut::Value(Value::Object(out)))
}

/// Execute one `composite` aggregation with an `after_key` cursor.
pub fn composite(
    context: &AggContext<'_>,
    docs: &[Matched],
    sources: &[CompositeSource],
    size: u32,
    after: Option<&BTreeMap<String, TermValue>>,
    aggs: &BTreeMap<String, Aggregation>,
    depth: usize,
) -> Result<AggOut, SearchError> {
    let mut buckets: BTreeMap<String, (Vec<(String, Value)>, Vec<Matched>)> = BTreeMap::new();
    for doc in docs {
        let mut key = Vec::with_capacity(sources.len());
        let mut skip = false;
        for source in sources {
            match composite_value(context, source, doc)? {
                Some(value) => key.push(value),
                None => {
                    skip = true;
                    break;
                }
            }
        }
        if skip {
            continue;
        }
        let text = key
            .iter()
            .map(|(_, value)| super::key_text(value))
            .collect::<Vec<_>>()
            .join("\u{1f}");
        if !buckets.contains_key(&text) {
            ensure_capacity(context, buckets.len() + 1)?;
        }
        buckets.entry(text).or_insert_with(|| (key, Vec::new())).1.push(*doc);
    }

    let mut rows: Vec<((Vec<(String, Value)>, Vec<Matched>), String)> = buckets
        .into_iter()
        .map(|(text, value)| (value, text))
        .collect();
    rows.sort_by(|left, right| compare_composite(&left.0 .0, &right.0 .0));

    if let Some(after) = after {
        rows.retain(|((key, _), _)| composite_after(key, after));
    }

    let mut nodes = Vec::new();
    let mut after_key: Option<Value> = None;
    for ((key, bucket_docs), _) in rows.into_iter().take(size as usize) {
        let children = run_aggs(context, &bucket_docs, aggs, depth + 1)?;
        let mut object = Map::new();
        let mut after_object = Map::new();
        for (name, value) in &key {
            object.insert(name.clone(), value.clone());
            after_object.insert(name.clone(), value.clone());
        }
        after_key = Some(Value::Object(after_object));
        nodes.push(BucketNode {
            key: Value::Object(object),
            key_as_string: None,
            doc_count: bucket_docs.len() as u64,
            aggs: children,
        });
    }
    let mut agg = BucketAgg::new(nodes);
    agg.after_key = after_key;
    Ok(AggOut::Bucket(agg))
}

fn composite_value(
    context: &AggContext<'_>,
    source: &CompositeSource,
    doc: &Matched,
) -> Result<Option<(String, Value)>, SearchError> {
    match source {
        CompositeSource::Terms {
            name,
            field,
            missing,
        } => {
            let (effective, ty) = doc_value_field(context, field, "composite")?;
            Ok(bucket_key(context, &effective, ty, doc, missing.as_ref())?
                .map(|(_, value)| (name.clone(), value)))
        }
        CompositeSource::Histogram {
            name,
            field,
            interval,
        } => {
            let (effective, ty) = doc_value_field(context, field, "composite")?;
            Ok(doc_numeric(context, &effective, ty, doc)?.map(|value| {
                let key = (value / interval).floor() * interval;
                (name.clone(), number_key(key).1)
            }))
        }
        CompositeSource::DateHistogram {
            name,
            field,
            interval,
        } => {
            let (effective, ty) = doc_value_field(context, field, "composite")?;
            Ok(doc_numeric(context, &effective, ty, doc)?.map(|value| {
                let key = date_key(value as i64, *interval, 0, 0);
                (name.clone(), Value::from(key))
            }))
        }
    }
}

fn compare_composite(left: &[(String, Value)], right: &[(String, Value)]) -> Ordering {
    for ((_, left), (_, right)) in left.iter().zip(right) {
        let ordering = match (left.as_f64(), right.as_f64()) {
            (Some(left), Some(right)) => left.partial_cmp(&right).unwrap_or(Ordering::Equal),
            _ => super::key_text(left).cmp(&super::key_text(right)),
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    Ordering::Equal
}

fn composite_after(key: &[(String, Value)], after: &BTreeMap<String, TermValue>) -> bool {
    for (name, value) in key {
        let Some(cursor) = after.get(name) else {
            continue;
        };
        let ordering = match (value.as_f64(), cursor.as_number()) {
            (Some(value), Some(cursor)) => {
                value.partial_cmp(&cursor).unwrap_or(Ordering::Equal)
            }
            _ => super::key_text(value).cmp(&cursor.as_text()),
        };
        match ordering {
            Ordering::Greater => return true,
            Ordering::Less => return false,
            Ordering::Equal => {}
        }
    }
    false
}

fn matches(
    context: &AggContext<'_>,
    query: &QueryNode,
    doc: &Matched,
) -> Result<Option<f32>, SearchError> {
    let executor = ExecContext::new(context.set, context.mapping, context.registry);
    executor.matches(query, doc.doc_ref.segment, doc.doc_ref.doc)
}

fn apply_query(
    context: &AggContext<'_>,
    docs: &[Matched],
    query: &QueryNode,
) -> Result<Vec<Matched>, SearchError> {
    let mut out = Vec::new();
    for doc in docs {
        if let Some(score) = matches(context, query, doc)? {
            let mut doc = *doc;
            doc.score = score;
            out.push(doc);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn calendar_boundaries_are_stable() {
        // 2024-03-15T10:00:00Z
        let millis = 1_710_500_400_000i64;
        assert_eq!(
            date_key(millis, DateInterval::Calendar(CalendarInterval::Day), 0, 0),
            1_710_460_800_000
        );
        // A +03:00 zone shifts the day boundary three hours earlier.
        assert_eq!(
            date_key(millis, DateInterval::Calendar(CalendarInterval::Day), 3 * 3_600_000, 0),
            1_710_460_800_000 - 3 * 3_600_000
        );
        let month = date_key(millis, DateInterval::Calendar(CalendarInterval::Month), 0, 0);
        assert_eq!(month, 1_709_251_200_000);
    }

    #[test]
    fn fixed_boundaries_honor_offset() {
        assert_eq!(date_key(1_000, DateInterval::FixedMillis(600), 0, 0), 600);
        assert_eq!(date_key(1_000, DateInterval::FixedMillis(600), 0, 100), 700);
        assert_eq!(date_key(-1, DateInterval::FixedMillis(600), 0, 0), -600);
    }

    #[test]
    fn sub_agg_ordering_reads_a_metric_value() {
        let mut aggs = BTreeMap::new();
        aggs.insert("total".to_string(), AggOut::Value(json!({"value": 5.0})));
        assert_eq!(sub_agg_number(&aggs, &["total".to_string()]), Some(5.0));
    }
}
