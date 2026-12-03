//! Fixed-interval `date_histogram` (`T052` extension; `contracts/query-ast-v1.md`
//! §7 marks the calendar form for Inc-3).
//!
//! Bucket boundaries are `floor(t / interval) * interval` over the UTC epoch in
//! milliseconds, so the boundary is deterministic and independent of the local
//! timezone. Calendar intervals are refused rather than approximated.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::error::SearchError;
use crate::mapping::{FieldTypeId, IndexMapping};
use crate::store::SegmentSet;

use crate::query::exec::numeric_value;
use crate::query::Matched;

/// Execute one `date_histogram` aggregation.
pub fn date_histogram(
    set: &SegmentSet,
    mapping: &IndexMapping,
    matched: &[Matched],
    field: &str,
    fixed_interval: &str,
    min_doc_count: u32,
) -> Result<Value, SearchError> {
    let interval = parse_fixed_interval(fixed_interval)?;
    let Some((effective, mapper)) = mapping.effective_field(field) else {
        return Err(SearchError::IllegalArgument {
            reason: format!("aggregation_execution_exception: field [{field}] is not mapped"),
        });
    };
    if mapper.field_type != FieldTypeId::Date {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "aggregation_execution_exception: field [{field}] is [{}], not date",
                mapper.field_type
            ),
        });
    }
    let ty = mapper.field_type;
    let mut buckets: BTreeMap<i64, u64> = BTreeMap::new();
    for matched in matched {
        let Some(reader) = set.reader(matched.doc_ref.segment) else {
            continue;
        };
        let Some(field_id) = reader.field_id(&effective) else {
            continue;
        };
        let Some(value) = numeric_value(reader, field_id, ty, matched.doc_ref.doc)? else {
            continue;
        };
        let millis = value as i64;
        let key = millis.div_euclid(interval) * interval;
        *buckets.entry(key).or_insert(0) += 1;
    }
    let rows: Vec<Value> = buckets
        .into_iter()
        .filter(|(_, count)| *count >= u64::from(min_doc_count))
        .map(|(key, count)| {
            json!({
                "key_as_string": format_epoch_millis(key),
                "key": key,
                "doc_count": count,
            })
        })
        .collect();
    Ok(json!({ "buckets": rows }))
}

/// Parse `1ms`, `30s`, `5m`, `2h`, `1d`, `1w`.
pub fn parse_fixed_interval(text: &str) -> Result<i64, SearchError> {
    let split = text
        .find(|ch: char| !ch.is_ascii_digit())
        .ok_or_else(|| SearchError::IllegalArgument {
            reason: format!("fixed_interval [{text}] has no unit"),
        })?;
    let (number, unit) = text.split_at(split);
    let value: i64 = number.parse().map_err(|_| SearchError::IllegalArgument {
        reason: format!("fixed_interval [{text}] has a non-numeric count"),
    })?;
    if value <= 0 {
        return Err(SearchError::IllegalArgument {
            reason: format!("fixed_interval [{text}] must be positive"),
        });
    }
    let unit = match unit {
        "ms" => 1,
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        "w" => 604_800_000,
        other => {
            return Err(SearchError::IllegalArgument {
                reason: format!("fixed_interval unit [{other}] is not ms|s|m|h|d|w"),
            });
        }
    };
    value
        .checked_mul(unit)
        .ok_or_else(|| SearchError::IllegalArgument {
            reason: format!("fixed_interval [{text}] overflows"),
        })
}

/// RFC 3339 UTC rendering from epoch milliseconds (no external date crate).
pub fn format_epoch_millis(millis: i64) -> String {
    let days = millis.div_euclid(86_400_000);
    let within = millis.rem_euclid(86_400_000);
    let (year, month, day) = civil_from_days(days);
    let hour = within / 3_600_000;
    let minute = (within / 60_000) % 60;
    let second = (within / 1_000) % 60;
    let milli = within % 1_000;
    format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{milli:03}Z"
    )
}

/// Howard Hinnant's `civil_from_days`: days since 1970-01-01 → civil date.
pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    let year = year + i64::from(month <= 2);
    (year, month as u32, day as u32)
}

/// Howard Hinnant's `days_from_civil`: civil date → days since 1970-01-01.
pub fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let month = i64::from(month);
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The start of the calendar bucket that contains `millis` (UTC).
///
/// Weeks start on Monday, matching the documented `date_histogram` calendar
/// rounding; months/quarters/years use the civil date. `millis` may be negative
/// (before the epoch) and still lands in the correct bucket.
pub fn calendar_bucket_start(millis: i64, interval: super::registry::CalendarInterval) -> i64 {
    use super::registry::CalendarInterval;
    let days = millis.div_euclid(86_400_000);
    match interval {
        CalendarInterval::Second => millis.div_euclid(1_000) * 1_000,
        CalendarInterval::Minute => millis.div_euclid(60_000) * 60_000,
        CalendarInterval::Hour => millis.div_euclid(3_600_000) * 3_600_000,
        CalendarInterval::Day => days * 86_400_000,
        CalendarInterval::Week => {
            // 1970-01-01 is a Thursday; shift so the week starts on Monday.
            let week = (days + 3).div_euclid(7);
            (week * 7 - 3) * 86_400_000
        }
        CalendarInterval::Month
        | CalendarInterval::Quarter
        | CalendarInterval::Year => {
            let (year, month, _) = civil_from_days(days);
            let month = match interval {
                CalendarInterval::Month => month,
                CalendarInterval::Quarter => ((month - 1) / 3) * 3 + 1,
                _ => 1,
            };
            days_from_civil(year, month, 1) * 86_400_000
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intervals_parse_into_milliseconds() {
        assert_eq!(parse_fixed_interval("1d").unwrap(), 86_400_000);
        assert_eq!(parse_fixed_interval("2h").unwrap(), 7_200_000);
        assert!(parse_fixed_interval("day").is_err());
        assert!(parse_fixed_interval("0d").is_err());
    }

    #[test]
    fn epoch_boundaries_are_utc_days() {
        assert_eq!(format_epoch_millis(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            format_epoch_millis(86_400_000 + 3_600_000 + 1),
            "1970-01-02T01:00:00.001Z"
        );
        // A negative timestamp lands on the previous UTC day, not on zero.
        assert_eq!(format_epoch_millis(-1), "1969-12-31T23:59:59.999Z");
    }
}
