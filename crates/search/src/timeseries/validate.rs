//! The TSDS refusal taxonomy (`T148`; `FR-OS-910`/`FR-OS-912`).
//!
//! Every refusal names the field and a stable bracket token:
//!
//! | token | when |
//! |---|---|
//! | `tsds_dimension_change` | a dimension is removed, retyped or un-designated |
//! | `tsds_metric_type_change` | a metric's type or metric kind changes |
//! | `tsds_not_time_series` | a TSDS-only operation names an ordinary index |
//! | `tsds_mode_required` | time-series parameters on an index without `index.mode` |
//!
//! The token is part of the wire reason, so a conformance case can assert the
//! taxonomy by name instead of matching a sentence.

use crate::error::SearchError;
use crate::index::IndexMetadata;
use crate::mapping::IndexMapping;

use super::field::TimeSeriesMetric;
use super::tsds::TsdsDescriptor;

/// Refuse an additive mapping update that would change a TSDS dimension.
pub fn refuse_dimension_change(field: &str, detail: &str) -> SearchError {
    SearchError::IllegalArgument {
        reason: format!("[tsds_dimension_change] dimension [{field}] {detail}"),
    }
}

/// Refuse an additive mapping update that would change a TSDS metric.
pub fn refuse_metric_type_change(field: &str, detail: &str) -> SearchError {
    SearchError::IllegalArgument {
        reason: format!("[tsds_metric_type_change] metric [{field}] {detail}"),
    }
}

/// Refuse a TSDS-only operation on an ordinary index.
pub fn refuse_non_tsds_index(index: &str) -> SearchError {
    SearchError::IllegalArgument {
        reason: format!(
            "[tsds_not_time_series] index [{index}] does not set [index.mode: time_series]"
        ),
    }
}

/// Require a descriptor, or refuse the ordinary index by name.
pub fn require_tsds<'a>(
    descriptor: Option<&'a TsdsDescriptor>,
    index: &str,
) -> Result<&'a TsdsDescriptor, SearchError> {
    descriptor.ok_or_else(|| refuse_non_tsds_index(index))
}

/// Validate one additive `PUT /{index}/_mapping` against TSDS invariants.
///
/// A non-TSDS index may not grow a dimension/metric designation; a TSDS index
/// may not retype, un-designate or re-designate an existing field. Adding an
/// ordinary field is allowed.
pub fn check_mapping_update(
    metadata: &IndexMetadata,
    update: &IndexMapping,
) -> Result<(), SearchError> {
    let existing = TsdsDescriptor::from_metadata(metadata)?;
    let requested = crate::timeseries::field::time_series_fields(update);
    if existing.is_none() {
        if let Some(first) = requested.first() {
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "[tsds_mode_required] field [{}] declares a time-series parameter on index \
                     [{}], which does not set [index.mode: time_series]",
                    first.path, metadata.name
                ),
            });
        }
        return Ok(());
    }
    let existing = existing.expect("checked above");
    for field in requested {
        let Some((_, current)) = metadata.mapping.effective_field(&field.path) else {
            // A new field: a new dimension would change the routing path, so it
            // is refused; a new metric is allowed and becomes visible.
            if field.dimension {
                return Err(refuse_dimension_change(
                    &field.path,
                    "cannot be added to an existing time-series index",
                ));
            }
            continue;
        };
        if current.time_series_dimension != field.dimension {
            return Err(refuse_dimension_change(
                &field.path,
                "changed its [time_series_dimension] designation",
            ));
        }
        if field.dimension && current.field_type != field.field_type {
            return Err(refuse_dimension_change(
                &field.path,
                &format!(
                    "changed from [{}] to [{}]",
                    current.field_type.as_str(),
                    field.field_type.as_str()
                ),
            ));
        }
        let current_metric = current
            .time_series_metric
            .as_deref()
            .and_then(TimeSeriesMetric::parse);
        if current_metric != field.metric {
            return Err(refuse_metric_type_change(
                &field.path,
                "changed its [time_series_metric] kind",
            ));
        }
        if field.metric.is_some() && current.field_type != field.field_type {
            return Err(refuse_metric_type_change(
                &field.path,
                &format!(
                    "changed from [{}] to [{}]",
                    current.field_type.as_str(),
                    field.field_type.as_str()
                ),
            ));
        }
        if field.dimension
            && !existing.routing_path.iter().any(|name| name == &field.path)
        {
            return Err(refuse_dimension_change(
                &field.path,
                "is not part of the declared routing_path",
            ));
        }
        if let Some(metric) = field.metric {
            super::field::validate_metric(&field.path, field.field_type, metric)?;
        }
    }
    // An update that omits an existing dimension does not remove it (additive
    // merge), but an explicit type change reaches `merged_with`; the check above
    // covers the designation change that would otherwise pass silently.
    for dimension in &existing.dimensions {
        if let Some((_, requested_mapper)) = update.effective_field(dimension) {
            let Some((_, current)) = metadata.mapping.effective_field(dimension) else {
                continue;
            };
            if current.field_type != requested_mapper.field_type {
                return Err(refuse_dimension_change(
                    dimension,
                    &format!(
                        "changed from [{}] to [{}]",
                        current.field_type.as_str(),
                        requested_mapper.field_type.as_str()
                    ),
                ));
            }
            if !requested_mapper.time_series_dimension {
                return Err(refuse_dimension_change(
                    dimension,
                    "lost its [time_series_dimension] designation",
                ));
            }
        }
    }
    for path in update.leaf_paths() {
        let Some((effective, requested)) = update.effective_field(&path) else {
            continue;
        };
        let Some((_, current)) = metadata.mapping.effective_field(&effective) else {
            continue;
        };
        if current.time_series_metric.is_some() && current.field_type != requested.field_type {
            return Err(refuse_metric_type_change(
                &effective,
                &format!(
                    "changed from [{}] to [{}]",
                    current.field_type.as_str(),
                    requested.field_type.as_str()
                ),
            ));
        }
    }
    Ok(())
}
