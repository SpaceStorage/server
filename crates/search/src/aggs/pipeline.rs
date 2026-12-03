//! Pipeline aggregations (`T090`; `FR-OS-706`, `FR-OS-707`).
//!
//! A pipeline runs after its siblings have produced values. `buckets_path` is
//! resolved against the real result tree; a path that cannot be expressed
//! (unknown parent, missing metric, a multi-value path) is refused naming the
//! original path, never treated as an empty series.
//!
//! | Kind | Output |
//! |---|---|
//! | `avg|sum|max|min|stats_bucket` | one value at the pipeline's level |
//! | `derivative|cumulative_sum|moving_fn` | a sibling bucket list |
//! | `bucket_script` | a value inside every parent bucket |
//! | `bucket_selector` | the parent bucket list, filtered |

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::error::SearchError;

use super::registry::{BucketPath, GapPolicy, MovingFunction, Pipeline, PipelineKind};
use super::metric::metric_number;
use super::{AggOut, BucketAgg, BucketNode};

/// Apply the `bucket_script`/`bucket_selector` pipelines declared inside one
/// bucket aggregation across the finished bucket list.
///
/// A script reads its bindings relative to the bucket (`total`, `total.value`),
/// so the whole `buckets_path` is resolved against [`BucketNode::aggs`]. A
/// selector drops the bucket when its expression is zero.
pub fn apply_bucket_pipelines(
    aggs: &BTreeMap<String, super::registry::Aggregation>,
    nodes: &mut Vec<BucketNode>,
) -> Result<(), SearchError> {
    for (name, agg) in aggs {
        let super::registry::Aggregation::Pipeline(pipeline) = agg else {
            continue;
        };
        match pipeline.kind {
            PipelineKind::BucketScript => {
                let script = pipeline.script.as_deref().unwrap_or_default();
                for node in nodes.iter_mut() {
                    let value = evaluate(script, pipeline, |binding| {
                        binding_value(pipeline, node, binding, 0)
                    })
                    .map_err(|detail| SearchError::UnsupportedOperation {
                        clause: "bucket_script".into(),
                        detail,
                    })?;
                    node.aggs
                        .insert(name.clone(), AggOut::Value(json!({ "value": value })));
                }
            }
            PipelineKind::BucketSelector => {
                let script = pipeline.script.as_deref().unwrap_or_default();
                let mut kept = Vec::with_capacity(nodes.len());
                for node in nodes.iter() {
                    let keep = evaluate(script, pipeline, |binding| {
                        binding_value(pipeline, node, binding, 0)
                    })
                    .map_err(|detail| SearchError::UnsupportedOperation {
                        clause: "bucket_selector".into(),
                        detail,
                    })?;
                    if keep != 0.0 {
                        kept.push(node.clone());
                    }
                }
                *nodes = kept;
            }
            _ => {}
        }
    }
    Ok(())
}

/// Apply one pipeline to the already-executed sibling aggregations.
pub fn apply(
    name: &str,
    pipeline: &Pipeline,
    out: &mut BTreeMap<String, AggOut>,
) -> Result<(), SearchError> {
    let first = pipeline
        .paths
        .first()
        .ok_or_else(|| refusal(&PipelinePath::missing(pipeline)))?;
    let parent = first.segments.first().cloned().unwrap_or_default();

    if !matches!(out.get(&parent), Some(AggOut::Bucket(_))) {
        return apply_single(name, pipeline, out, &parent);
    }

    let rest: Vec<String> = first.segments.iter().skip(1).cloned().collect();
    let Some(AggOut::Bucket(buckets)) = out.get(&parent) else {
        unreachable!("checked above");
    };
    // Keep the sibling bucket list in the response: a pipeline adds a value
    // beside its parent, it does not consume it. Several pipelines may read the
    // same parent, so every one resolves against a copy.
    let mut buckets = buckets.clone();
    let series = series(&buckets.buckets, &rest, pipeline, &first.original)?;
    match pipeline.kind {
        PipelineKind::AvgBucket
        | PipelineKind::SumBucket
        | PipelineKind::MaxBucket
        | PipelineKind::MinBucket
        | PipelineKind::StatsBucket => {
            out.insert(name.to_string(), AggOut::Value(stats_value(pipeline.kind, &series)));
        }
        PipelineKind::Derivative => {
            let values = derivative(&series, pipeline.gap_policy);
            out.insert(
                name.to_string(),
                AggOut::Bucket(series_buckets(name, &buckets.buckets, values)),
            );
        }
        PipelineKind::CumulativeSum => {
            let mut running = 0.0;
            let values: Vec<Option<f64>> = series
                .iter()
                .map(|value| match value {
                    Some(value) => {
                        running += value;
                        Some(running)
                    }
                    None => None,
                })
                .collect();
            out.insert(
                name.to_string(),
                AggOut::Bucket(series_buckets(name, &buckets.buckets, values)),
            );
        }
        PipelineKind::MovingFn => {
            let values = moving_values(&series, pipeline);
            out.insert(
                name.to_string(),
                AggOut::Bucket(series_buckets(name, &buckets.buckets, values)),
            );
        }
        PipelineKind::BucketScript => {
            let script = pipeline.script.as_deref().unwrap_or_default();
            for (index, node) in buckets.buckets.iter_mut().enumerate() {
                let value = evaluate(script, pipeline, |binding| {
                    binding_value(pipeline, node, binding, index)
                })
                .map_err(|detail| SearchError::UnsupportedOperation {
                    clause: "bucket_script".into(),
                    detail,
                })?;
                node.aggs
                    .insert(name.to_string(), AggOut::Value(json!({ "value": value })));
            }
            out.insert(parent, AggOut::Bucket(buckets));
        }
        PipelineKind::BucketSelector => {
            let script = pipeline.script.as_deref().unwrap_or_default();
            let mut kept = Vec::with_capacity(buckets.buckets.len());
            for (index, node) in buckets.buckets.iter().enumerate() {
                let keep = evaluate(script, pipeline, |binding| {
                    binding_value(pipeline, node, binding, index)
                })
                .map_err(|detail| SearchError::UnsupportedOperation {
                    clause: "bucket_selector".into(),
                    detail,
                })?;
                if keep != 0.0 {
                    kept.push(node.clone());
                }
            }
            buckets.buckets = kept;
            out.insert(parent, AggOut::Bucket(buckets));
        }
    }
    Ok(())
}

/// A path whose parent is a sibling metric, not a bucket list.
fn apply_single(
    name: &str,
    pipeline: &Pipeline,
    out: &mut BTreeMap<String, AggOut>,
    parent: &str,
) -> Result<(), SearchError> {
    let path = pipeline
        .paths
        .first()
        .ok_or_else(|| refusal(&PipelinePath::missing(pipeline)))?;
    if path.segments.len() != 1 {
        return Err(refusal(path));
    }
    let Some(AggOut::Value(value)) = out.get(parent) else {
        return Err(refusal(path));
    };
    let number = metric_number(value).ok_or_else(|| refusal(path))?;
    match pipeline.kind {
        PipelineKind::AvgBucket
        | PipelineKind::SumBucket
        | PipelineKind::MaxBucket
        | PipelineKind::MinBucket => {
            out.insert(name.to_string(), AggOut::Value(json!({ "value": number })));
        }
        PipelineKind::StatsBucket => {
            out.insert(
                name.to_string(),
                AggOut::Value(json!({
                    "count": 1,
                    "min": number,
                    "max": number,
                    "avg": number,
                    "sum": number,
                })),
            );
        }
        _ => return Err(refusal(path)),
    }
    Ok(())
}

fn series(
    nodes: &[BucketNode],
    path: &[String],
    pipeline: &Pipeline,
    original: &str,
) -> Result<Vec<Option<f64>>, SearchError> {
    if path.is_empty() {
        return Err(SearchError::UnsupportedOperation {
            clause: "buckets_path".into(),
            detail: format!(
                "buckets_path [{original}] names a bucket aggregation but no metric; name the \
                 metric as parent>metric"
            ),
        });
    }
    let mut values = Vec::with_capacity(nodes.len());
    for node in nodes {
        let value = lookup(&node.aggs, path);
        let value = match value {
            Some(value) => Some(value),
            None if matches!(pipeline.gap_policy, GapPolicy::InsertZeros) => Some(0.0),
            None => None,
        };
        values.push(value);
    }
    if values.iter().all(Option::is_none) {
        return Err(SearchError::UnsupportedOperation {
            clause: "buckets_path".into(),
            detail: format!(
                "buckets_path [{original}] does not resolve to a numeric value in any bucket"
            ),
        });
    }
    Ok(values)
}

fn lookup(aggs: &BTreeMap<String, AggOut>, path: &[String]) -> Option<f64> {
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

fn binding_value(
    pipeline: &Pipeline,
    node: &BucketNode,
    binding: &str,
    _index: usize,
) -> Option<f64> {
    let path = pipeline.paths.iter().find(|path| path.name == binding)?;
    // A script binding is relative to the bucket (`total`, `total.value`), so
    // the full path resolves against the bucket's own sub-aggregations.
    lookup(&node.aggs, &path.segments)
}

fn stats_value(kind: PipelineKind, series: &[Option<f64>]) -> Value {
    let values: Vec<f64> = series.iter().filter_map(|value| *value).collect();
    if values.is_empty() {
        return json!({ "value": Value::Null });
    }
    let sum: f64 = values.iter().sum();
    let min = values.iter().copied().fold(f64::INFINITY, f64::min);
    let max = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let avg = sum / values.len() as f64;
    match kind {
        PipelineKind::AvgBucket => json!({ "value": number(avg) }),
        PipelineKind::SumBucket => json!({ "value": number(sum) }),
        PipelineKind::MaxBucket => json!({ "value": number(max) }),
        PipelineKind::MinBucket => json!({ "value": number(min) }),
        PipelineKind::StatsBucket => json!({
            "count": values.len(),
            "min": number(min),
            "max": number(max),
            "avg": number(avg),
            "sum": number(sum),
        }),
        _ => unreachable!("caller restricts the kind"),
    }
}

fn derivative(series: &[Option<f64>], gap: GapPolicy) -> Vec<Option<f64>> {
    let mut out = Vec::with_capacity(series.len());
    let mut previous: Option<f64> = None;
    for value in series {
        let current = match value {
            Some(value) => Some(*value),
            None if matches!(gap, GapPolicy::InsertZeros) => Some(0.0),
            None => None,
        };
        out.push(match (previous, current) {
            (Some(previous), Some(current)) => Some(current - previous),
            _ => None,
        });
        if current.is_some() {
            previous = current;
        }
        if matches!(gap, GapPolicy::InsertZeros) {
            previous = current;
        }
    }
    out
}

fn moving_values(series: &[Option<f64>], pipeline: &Pipeline) -> Vec<Option<f64>> {
    let window = pipeline.window.max(1);
    let mut out = Vec::with_capacity(series.len());
    for index in 0..series.len() {
        let start = index.saturating_sub(window - 1);
        let values: Vec<f64> = series[start..=index]
            .iter()
            .filter_map(|value| *value)
            .collect();
        let value = match pipeline.moving_fn.unwrap_or(MovingFunction::UnweightedAvg) {
            MovingFunction::UnweightedAvg => {
                if values.is_empty() {
                    None
                } else {
                    Some(values.iter().sum::<f64>() / values.len() as f64)
                }
            }
            MovingFunction::Sum => Some(values.iter().sum()),
            MovingFunction::Min => values.iter().copied().reduce(f64::min),
            MovingFunction::Max => values.iter().copied().reduce(f64::max),
        };
        out.push(value);
    }
    out
}

fn series_buckets(name: &str, source: &[BucketNode], values: Vec<Option<f64>>) -> BucketAgg {
    let mut agg = BucketAgg::new(
        source
            .iter()
            .zip(values)
            .map(|(node, value)| {
                let mut aggs = BTreeMap::new();
                aggs.insert(name.to_string(), AggOut::Value(json!({ "value": number_or_null(value) })));
                BucketNode {
                    key: node.key.clone(),
                    key_as_string: node.key_as_string.clone(),
                    doc_count: node.doc_count,
                    aggs,
                }
            })
            .collect(),
    );
    agg.after_key = None;
    agg
}

fn number(value: f64) -> Value {
    serde_json::Number::from_f64(value)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

fn number_or_null(value: Option<f64>) -> Value {
    value.map(number).unwrap_or(Value::Null)
}

fn refusal(path: &BucketPath) -> SearchError {
    SearchError::UnsupportedOperation {
        clause: "buckets_path".into(),
        detail: format!(
            "buckets_path [{}] cannot be expressed: the parent bucket aggregation and metric \
             named by every segment must exist in this response",
            path.original
        ),
    }
}

struct PipelinePath;
impl PipelinePath {
    fn missing(pipeline: &Pipeline) -> BucketPath {
        let _ = pipeline;
        BucketPath {
            name: String::new(),
            segments: Vec::new(),
            original: String::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// The bounded script expression subset
// ---------------------------------------------------------------------------

/// Evaluate a `bucket_script`/`bucket_selector` expression.
///
/// The grammar is the documented arithmetic core: numbers, variable names,
/// `+ - * / %`, parentheses, comparisons and `&&`/`||`. Anything else is a
/// named refusal, never a silently wrong number.
fn evaluate(
    script: &str,
    pipeline: &Pipeline,
    resolve: impl Fn(&str) -> Option<f64>,
) -> Result<f64, String> {
    let mut parser = Expr {
        bytes: script.as_bytes(),
        position: 0,
        resolve,
        suppress: 0,
    };
    let value = parser
        .expression()
        .map_err(|detail| format!("script [{script}]: {detail}"))?;
    parser.skip_space();
    if parser.position != parser.bytes.len() {
        return Err(format!(
            "script [{script}]: unexpected trailing bytes at offset {}",
            parser.position
        ));
    }
    let _ = pipeline;
    Ok(value)
}

struct Expr<'a, F: Fn(&str) -> Option<f64>> {
    bytes: &'a [u8],
    position: usize,
    resolve: F,
    /// Non-zero while parsing a short-circuited right operand: variables are
    /// consumed for syntax but resolved to zero, so `0 && missing` is false
    /// instead of naming `missing` as an error.
    suppress: usize,
}

impl<F: Fn(&str) -> Option<f64>> Expr<'_, F> {
    fn expression(&mut self) -> Result<f64, String> {
        self.or_expression()
    }

    fn or_expression(&mut self) -> Result<f64, String> {
        let mut left = self.and_expression()?;
        loop {
            self.skip_space();
            if self.take(b"||") {
                let short = left != 0.0;
                if short {
                    self.suppress += 1;
                }
                let right = self.and_expression();
                if short {
                    self.suppress -= 1;
                }
                let right = right?;
                left = f64::from(u8::from(left != 0.0 || right != 0.0));
            } else {
                return Ok(left);
            }
        }
    }

    fn and_expression(&mut self) -> Result<f64, String> {
        let mut left = self.comparison()?;
        loop {
            self.skip_space();
            if self.take(b"&&") {
                let short = left == 0.0;
                if short {
                    self.suppress += 1;
                }
                let right = self.comparison();
                if short {
                    self.suppress -= 1;
                }
                let right = right?;
                left = f64::from(u8::from(left != 0.0 && right != 0.0));
            } else {
                return Ok(left);
            }
        }
    }

    fn comparison(&mut self) -> Result<f64, String> {
        let left = self.additive()?;
        self.skip_space();
        for (token, op) in [
            (">=", 0u8),
            ("<=", 1),
            ("==", 2),
            ("!=", 3),
            (">", 4),
            ("<", 5),
        ] {
            if self.take(token.as_bytes()) {
                let right = self.additive()?;
                let result = match op {
                    0 => left >= right,
                    1 => left <= right,
                    2 => (left - right).abs() < f64::EPSILON,
                    3 => (left - right).abs() >= f64::EPSILON,
                    4 => left > right,
                    _ => left < right,
                };
                return Ok(f64::from(u8::from(result)));
            }
        }
        Ok(left)
    }

    fn additive(&mut self) -> Result<f64, String> {
        let mut left = self.multiplicative()?;
        loop {
            self.skip_space();
            if self.take(b"+") {
                left += self.multiplicative()?;
            } else if self.take(b"-") {
                left -= self.multiplicative()?;
            } else {
                return Ok(left);
            }
        }
    }

    fn multiplicative(&mut self) -> Result<f64, String> {
        let mut left = self.unary()?;
        loop {
            self.skip_space();
            if self.take(b"*") {
                left *= self.unary()?;
            } else if self.take(b"/") {
                let right = self.unary()?;
                if right == 0.0 {
                    return Err("division by zero".into());
                }
                left /= right;
            } else if self.take(b"%") {
                let right = self.unary()?;
                if right == 0.0 {
                    return Err("division by zero".into());
                }
                left %= right;
            } else {
                return Ok(left);
            }
        }
    }

    fn unary(&mut self) -> Result<f64, String> {
        self.skip_space();
        if self.take(b"-") {
            return Ok(-self.unary()?);
        }
        if self.take(b"+") {
            return Ok(self.unary()?);
        }
        if self.take(b"(") {
            let value = self.expression()?;
            self.skip_space();
            if !self.take(b")") {
                return Err("missing ')'".into());
            }
            return Ok(value);
        }
        if self.position < self.bytes.len()
            && (self.bytes[self.position].is_ascii_digit() || self.bytes[self.position] == b'.')
        {
            let start = self.position;
            while self.position < self.bytes.len()
                && (self.bytes[self.position].is_ascii_digit()
                    || self.bytes[self.position] == b'.'
                    || self.bytes[self.position] == b'e'
                    || self.bytes[self.position] == b'E'
                    || self.bytes[self.position] == b'-'
                    || self.bytes[self.position] == b'+')
            {
                // Stop at a sign that is not part of an exponent.
                if (self.bytes[self.position] == b'-' || self.bytes[self.position] == b'+')
                    && self.position > start
                {
                    let previous = self.bytes[self.position - 1];
                    if previous != b'e' && previous != b'E' {
                        break;
                    }
                }
                self.position += 1;
            }
            let text = std::str::from_utf8(&self.bytes[start..self.position]).unwrap_or("");
            return text
                .parse::<f64>()
                .map_err(|_| format!("number [{text}] does not parse"));
        }
        let start = self.position;
        while self.position < self.bytes.len()
            && (self.bytes[self.position].is_ascii_alphanumeric()
                || self.bytes[self.position] == b'_')
        {
            self.position += 1;
        }
        if start == self.position {
            return Err(format!("unexpected token at offset {}", self.position));
        }
        let name = std::str::from_utf8(&self.bytes[start..self.position]).unwrap_or("");
        match name {
            "true" => Ok(1.0),
            "false" | "null" => Ok(0.0),
            _ if self.suppress > 0 => Ok(0.0),
            _ => (self.resolve)(name)
                .ok_or_else(|| format!("buckets_path binding [{name}] is not numeric in this bucket")),
        }
    }

    fn take(&mut self, token: &[u8]) -> bool {
        if self.bytes[self.position..].starts_with(token) {
            self.position += token.len();
            true
        } else {
            false
        }
    }

    fn skip_space(&mut self) {
        while self.position < self.bytes.len() && self.bytes[self.position].is_ascii_whitespace() {
            self.position += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expr(text: &str, lookup: impl Fn(&str) -> Option<f64>) -> Result<f64, String> {
        evaluate(text, &dummy(), lookup)
    }

    fn dummy() -> Pipeline {
        Pipeline {
            kind: PipelineKind::BucketScript,
            paths: Vec::new(),
            window: 0,
            moving_fn: None,
            script: None,
            gap_policy: GapPolicy::Skip,
        }
    }

    #[test]
    fn arithmetic_and_comparisons_parse() {
        assert_eq!(expr("2 + 3 * 4", |_| None).unwrap(), 14.0);
        assert_eq!(expr("(2 + 3) * 4", |_| None).unwrap(), 20.0);
        assert_eq!(expr("t > 1", |name| (name == "t").then_some(3.0)).unwrap(), 1.0);
        assert_eq!(expr("t > 1 && u", |name| (name == "t").then_some(0.0)).unwrap(), 0.0);
        assert_eq!(expr("-2 + 1", |_| None).unwrap(), -1.0);
    }

    #[test]
    fn an_unknown_binding_is_named() {
        let error = expr("missing * 2", |_| None).unwrap_err();
        assert!(error.contains("missing"), "{error}");
    }

    #[test]
    fn a_derivative_skips_the_first_bucket() {
        let values = derivative(&[Some(1.0), Some(3.0), Some(6.0)], GapPolicy::Skip);
        assert_eq!(values, vec![None, Some(2.0), Some(3.0)]);
    }
}
