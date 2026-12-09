//! Scalar function evaluation (`025` T172, FR-CH-167–183/219).
//!
//! Dispatch is on [`Impl`], the registry's own selector. There is no second
//! `match name` here: the canonical spelling and the result type were fixed at
//! bind time, and this module only computes the value.
//!
//! Null handling is shared: any `NULL` argument yields `NULL` for every
//! function except the explicitly null-aware `ifNull`, `coalesce`, `isNull`,
//! `isNotNull`, `assumeNotNull`, `toNullable` and `nullIf`, which inspect their
//! arguments before the generic propagation.

use std::collections::BTreeSet;
use std::hash::Hasher;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

use spacestorage_query::functions::Impl;
use spacestorage_query::relational::LiteralValue;
use spacestorage_types::cql::{civil_from_days, days_from_civil};

use crate::error::ColumnarError;

/// Per-statement execution context for the info functions and the date/time
/// functions that read "now".
#[derive(Debug, Clone)]
pub struct EvalEnv {
    pub now: i64,
    pub today: i32,
    pub database: String,
    pub user: String,
    pub hostname: String,
    pub version: String,
    pub uptime: u64,
    /// `025` W5: loaded dictionaries for this statement (`FR-CH-162`).
    pub dictionaries: Option<std::sync::Arc<crate::dictionary::DictionarySnapshot>>,
}

impl Default for EvalEnv {
    fn default() -> Self {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs() as i64)
            .unwrap_or(0);
        Self {
            now,
            today: (now / 86_400) as i32,
            database: "default".to_string(),
            user: "default".to_string(),
            hostname: hostname(),
            version: spacestorage_query::functions::SERVER_VERSION.to_string(),
            uptime: uptime_seconds(),
            dictionaries: None,
        }
    }
}

fn hostname() -> String {
    let mut buffer = [0u8; 256];
    // SAFETY: `buffer` is a valid writable slice of the declared length.
    let rc = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) };
    if rc != 0 {
        return "localhost".to_string();
    }
    let end = buffer.iter().position(|byte| *byte == 0).unwrap_or(buffer.len());
    String::from_utf8_lossy(&buffer[..end]).into_owned()
}

fn uptime_seconds() -> u64 {
    use std::sync::OnceLock;
    use std::time::Instant;
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs()
}

type R = Result<LiteralValue, ColumnarError>;

const LOGICAL_ERROR: u16 = 49;

fn bad(message: impl Into<String>) -> ColumnarError {
    ColumnarError::refused(LOGICAL_ERROR, "LOGICAL_ERROR", message.into())
}

fn type_error(message: impl Into<String>) -> ColumnarError {
    ColumnarError::type_mismatch("function_argument", message.into())
}

fn as_f64(value: &LiteralValue) -> Result<f64, ColumnarError> {
    match value {
        LiteralValue::UInt(value) => Ok(*value as f64),
        LiteralValue::Int(value) => Ok(*value as f64),
        LiteralValue::Float(value) => Ok(*value),
        LiteralValue::Float32(value) => Ok(*value as f64),
        LiteralValue::UInt128(value) => Ok(*value as f64),
        LiteralValue::Int128(value) => Ok(*value as f64),
        LiteralValue::Bool(value) => Ok(if *value { 1.0 } else { 0.0 }),
        LiteralValue::Decimal(value) => Ok(value
            .coefficient
            .to_string()
            .parse::<f64>()
            .unwrap_or(0.0)
            / 10_f64.powi(i32::from(value.scale))),
        LiteralValue::Date(days) => Ok(*days as f64),
        LiteralValue::Date32(days) => Ok(*days as f64),
        LiteralValue::DateTime(seconds) => Ok(*seconds as f64),
        other => Err(type_error(format!("{other:?} is not numeric"))),
    }
}

fn as_i64(value: &LiteralValue) -> Result<i64, ColumnarError> {
    match value {
        LiteralValue::UInt(value) => i64::try_from(*value)
            .map_err(|_| type_error(format!("{value} does not fit an integer"))),
        LiteralValue::Int(value) => Ok(*value),
        LiteralValue::Bool(value) => Ok(i64::from(*value)),
        LiteralValue::Float(value) => Ok(*value as i64),
        LiteralValue::Float32(value) => Ok(*value as i64),
        LiteralValue::Date(days) => Ok(i64::from(*days)),
        LiteralValue::Date32(days) => Ok(i64::from(*days)),
        LiteralValue::DateTime(seconds) => Ok(*seconds),
        LiteralValue::DateTime64 { ticks, precision } => Ok(ticks / 10_i64.pow(u32::from(*precision))),
        LiteralValue::UInt128(value) => i64::try_from(*value)
            .map_err(|_| type_error(format!("{value} does not fit an integer"))),
        LiteralValue::Int128(value) => i64::try_from(*value)
            .map_err(|_| type_error(format!("{value} does not fit an integer"))),
        other => Err(type_error(format!("{other:?} is not an integer"))),
    }
}

fn as_u64(value: &LiteralValue) -> Result<u64, ColumnarError> {
    let signed = as_i64(value)?;
    u64::try_from(signed).map_err(|_| type_error(format!("{signed} is negative")))
}

fn as_string(value: &LiteralValue) -> Result<String, ColumnarError> {
    match value {
        LiteralValue::String(text) => Ok(text.clone()),
        LiteralValue::FixedString(bytes) => Ok(String::from_utf8_lossy(bytes).into_owned()),
        LiteralValue::Enum { name, .. } => Ok(name.clone()),
        other => Err(type_error(format!("{other:?} is not a string"))),
    }
}

fn as_bytes(value: &LiteralValue) -> Result<Vec<u8>, ColumnarError> {
    match value {
        LiteralValue::String(text) => Ok(text.as_bytes().to_vec()),
        LiteralValue::FixedString(bytes) => Ok(bytes.clone()),
        other => Err(type_error(format!("{other:?} is not a byte string"))),
    }
}

fn as_array(value: &LiteralValue) -> Result<&[LiteralValue], ColumnarError> {
    match value {
        LiteralValue::Array(items) => Ok(items),
        other => Err(type_error(format!("{other:?} is not an array"))),
    }
}

fn bool_u8(value: bool) -> LiteralValue {
    LiteralValue::UInt(u64::from(value))
}

fn bit_result(reference: &LiteralValue, bits: u64) -> LiteralValue {
    match reference {
        LiteralValue::Int(_) | LiteralValue::Int128(_) | LiteralValue::Int256(_) => {
            LiteralValue::Int(bits as i64)
        }
        _ => LiteralValue::UInt(bits),
    }
}

fn uint(value: u64) -> LiteralValue {
    LiteralValue::UInt(value)
}

fn int(value: i64) -> LiteralValue {
    LiteralValue::Int(value)
}

fn float(value: f64) -> LiteralValue {
    LiteralValue::Float(value)
}

fn string(value: String) -> LiteralValue {
    LiteralValue::String(value)
}

fn json_document(value: &LiteralValue) -> Result<&serde_json::Value, ColumnarError> {
    match value {
        LiteralValue::Json(value) => Ok(value),
        other => Err(type_error(format!("{other:?} is not JSON"))),
    }
}

/// Walk `path` (`String` keys or integer indices) from `document`. A path
/// deeper than the documented default bound is refused `36` by name rather
/// than guessed (`FR-CH-172`).
fn json_at<'a>(
    document: &'a serde_json::Value,
    path: &[LiteralValue],
) -> Result<Option<&'a serde_json::Value>, ColumnarError> {
    let bound = usize::from(spacestorage_types::DEFAULT_JSON_MAX_DYNAMIC_DEPTH);
    if path.len() > bound {
        return Err(ColumnarError::refused(
            36,
            "json_path",
            format!(
                "JSON path has {} segment(s), beyond the declared depth {bound}",
                path.len()
            ),
        ));
    }
    let mut current = document;
    for segment in path {
        current = match (current, segment) {
            (serde_json::Value::Object(map), LiteralValue::String(key)) => match map.get(key) {
                Some(value) => value,
                None => return Ok(None),
            },
            (serde_json::Value::Object(map), LiteralValue::FixedString(bytes)) => {
                let key = String::from_utf8_lossy(bytes);
                match map.get(key.as_ref()) {
                    Some(value) => value,
                    None => return Ok(None),
                }
            }
            (serde_json::Value::Array(items), LiteralValue::UInt(index)) => {
                match items.get(*index as usize) {
                    Some(value) => value,
                    None => return Ok(None),
                }
            }
            (serde_json::Value::Array(items), LiteralValue::Int(index)) if *index >= 0 => {
                match items.get(*index as usize) {
                    Some(value) => value,
                    None => return Ok(None),
                }
            }
            _ => return Ok(None),
        };
    }
    Ok(Some(current))
}

fn json_type_name(value: &serde_json::Value) -> &'static str {
    match value {
        serde_json::Value::Null => "Null",
        serde_json::Value::Bool(_) => "Bool",
        serde_json::Value::Number(number) if number.is_f64() => "Float64",
        serde_json::Value::Number(number) if number.as_i64().is_some() => "Int64",
        serde_json::Value::Number(_) => "UInt64",
        serde_json::Value::String(_) => "String",
        serde_json::Value::Array(_) => "Array",
        serde_json::Value::Object(_) => "Object",
    }
}

fn extract_string(value: Option<&serde_json::Value>) -> String {
    match value {
        Some(serde_json::Value::String(text)) => text.clone(),
        _ => String::new(),
    }
}

fn extract_int(value: Option<&serde_json::Value>) -> i64 {
    match value {
        Some(serde_json::Value::Number(number)) => number.as_i64().unwrap_or(0),
        Some(serde_json::Value::Bool(flag)) => i64::from(*flag),
        _ => 0,
    }
}

fn extract_uint(value: Option<&serde_json::Value>) -> u64 {
    match value {
        Some(serde_json::Value::Number(number)) => number.as_u64().unwrap_or(0),
        Some(serde_json::Value::Bool(flag)) => u64::from(*flag),
        _ => 0,
    }
}

fn extract_float(value: Option<&serde_json::Value>) -> f64 {
    match value {
        Some(serde_json::Value::Number(number)) => number.as_f64().unwrap_or(0.0),
        Some(serde_json::Value::Bool(flag)) => {
            if *flag {
                1.0
            } else {
                0.0
            }
        }
        _ => 0.0,
    }
}

/// Evaluate one registry implementation over already-evaluated arguments.
pub fn evaluate(implementation: Impl, args: &[LiteralValue], env: &EvalEnv) -> R {
    use Impl::*;

    // The null-aware functions inspect their own arguments first.
    match implementation {
        IfNull => {
            return Ok(match args.first() {
                Some(LiteralValue::Null) | None => args.get(1).cloned().unwrap_or(LiteralValue::Null),
                Some(value) => value.clone(),
            })
        }
        Coalesce => {
            return Ok(args
                .iter()
                .find(|value| !matches!(value, LiteralValue::Null))
                .cloned()
                .unwrap_or(LiteralValue::Null))
        }
        IsNull => return Ok(bool_u8(matches!(args.first(), Some(LiteralValue::Null)))),
        IsNotNull => return Ok(bool_u8(!matches!(args.first(), Some(LiteralValue::Null)))),
        AssumeNotNull => return Ok(args.first().cloned().unwrap_or(LiteralValue::Null)),
        ToNullable => return Ok(args.first().cloned().unwrap_or(LiteralValue::Null)),
        NullIf => {
            let equal = match (args.first(), args.get(1)) {
                (Some(left), Some(right)) => {
                    matches!(left, LiteralValue::Null) || matches!(right, LiteralValue::Null)
                        || left == right
                }
                _ => false,
            };
            return Ok(if equal {
                LiteralValue::Null
            } else {
                args.first().cloned().unwrap_or(LiteralValue::Null)
            });
        }
        MultiIf => {
            let mut index = 0;
            while index + 1 < args.len() {
                if matches!(args[index], LiteralValue::Null) {
                    index += 2;
                    continue;
                }
                if as_truth(args[index].clone())? {
                    return Ok(args[index + 1].clone());
                }
                index += 2;
            }
            return Ok(args
                .get(index)
                .cloned()
                .unwrap_or(LiteralValue::Null));
        }
        If => {
            if matches!(args.first(), Some(LiteralValue::Null)) {
                return Ok(LiteralValue::Null);
            }
            let condition = as_truth(args.first().cloned().unwrap_or(LiteralValue::Null))?;
            return Ok(args
                .get(if condition { 1 } else { 2 })
                .cloned()
                .unwrap_or(LiteralValue::Null));
        }
        _ => {}
    }

    if args.iter().any(|value| matches!(value, LiteralValue::Null)) {
        return Ok(LiteralValue::Null);
    }

    match implementation {
        // -- array ---------------------------------------------------------
        Length => match args.first() {
            Some(LiteralValue::Array(items)) => Ok(uint(items.len() as u64)),
            Some(LiteralValue::Map(pairs)) => Ok(uint(pairs.len() as u64)),
            Some(LiteralValue::Tuple(items)) => Ok(uint(items.len() as u64)),
            Some(LiteralValue::String(text)) => Ok(uint(text.len() as u64)),
            Some(LiteralValue::FixedString(bytes)) => Ok(uint(bytes.len() as u64)),
            other => Err(type_error(format!("length({other:?})"))),
        },
        Empty => Ok(bool_u8(match args.first() {
            Some(LiteralValue::Array(items)) => items.is_empty(),
            Some(LiteralValue::String(text)) => text.is_empty(),
            Some(LiteralValue::FixedString(bytes)) => bytes.is_empty(),
            _ => false,
        })),
        NotEmpty => Ok(bool_u8(match args.first() {
            Some(LiteralValue::Array(items)) => !items.is_empty(),
            Some(LiteralValue::String(text)) => !text.is_empty(),
            Some(LiteralValue::FixedString(bytes)) => !bytes.is_empty(),
            _ => true,
        })),
        Has => {
            let items = as_array(&args[0])?;
            Ok(bool_u8(items.contains(&args[1])))
        }
        HasAll => {
            let items = as_array(&args[0])?;
            let needles = as_array(&args[1])?;
            Ok(bool_u8(needles.iter().all(|needle| items.contains(needle))))
        }
        HasAny => {
            let items = as_array(&args[0])?;
            let needles = as_array(&args[1])?;
            Ok(bool_u8(needles.iter().any(|needle| items.contains(needle))))
        }
        IndexOf => {
            let items = as_array(&args[0])?;
            Ok(uint(
                items
                    .iter()
                    .position(|item| item == &args[1])
                    .map(|index| index as u64 + 1)
                    .unwrap_or(0),
            ))
        }
        CountEqual => {
            let items = as_array(&args[0])?;
            Ok(uint(items.iter().filter(|item| **item == args[1]).count() as u64))
        }
        ArrayConcat => {
            let mut out = Vec::new();
            for arg in args {
                out.extend_from_slice(as_array(arg)?);
            }
            Ok(LiteralValue::Array(out))
        }
        ArraySlice => {
            let items = as_array(&args[0])?;
            let offset = as_i64(&args[1])?;
            let length = match args.get(2) {
                Some(value) => as_i64(value)?.max(0) as usize,
                None => items.len(),
            };
            let start = if offset > 0 {
                (offset - 1) as usize
            } else if offset < 0 {
                items.len().saturating_sub((-offset) as usize)
            } else {
                0
            };
            let start = start.min(items.len());
            let end = (start + length).min(items.len());
            Ok(LiteralValue::Array(items[start..end].to_vec()))
        }
        ArrayReverse => {
            let mut items = as_array(&args[0])?.to_vec();
            items.reverse();
            Ok(LiteralValue::Array(items))
        }
        ArraySort | ArrayReverseSort => {
            let mut items = as_array(&args[0])?.to_vec();
            items.sort_by(compare_literals);
            if matches!(implementation, ArrayReverseSort) {
                items.reverse();
            }
            Ok(LiteralValue::Array(items))
        }
        ArrayDistinct => {
            let mut seen = BTreeSet::new();
            let mut out = Vec::new();
            for item in as_array(&args[0])? {
                let key = format!("{item:?}");
                if seen.insert(key) {
                    out.push(item.clone());
                }
            }
            Ok(LiteralValue::Array(out))
        }
        ArrayEnumerate => Ok(LiteralValue::Array(
            (1..=as_array(&args[0])?.len() as u64)
                .map(LiteralValue::UInt)
                .collect(),
        )),
        ArrayPopBack => {
            let mut items = as_array(&args[0])?.to_vec();
            items.pop();
            Ok(LiteralValue::Array(items))
        }
        ArrayPopFront => {
            let mut items = as_array(&args[0])?.to_vec();
            if !items.is_empty() {
                items.remove(0);
            }
            Ok(LiteralValue::Array(items))
        }
        ArrayPushBack => {
            let mut items = as_array(&args[0])?.to_vec();
            items.push(args[1].clone());
            Ok(LiteralValue::Array(items))
        }
        ArrayPushFront => {
            let mut items = as_array(&args[0])?.to_vec();
            items.insert(0, args[1].clone());
            Ok(LiteralValue::Array(items))
        }
        Range => {
            let (start, end, step) = match args.len() {
                1 => (0, as_i64(&args[0])?, 1),
                2 => (as_i64(&args[0])?, as_i64(&args[1])?, 1),
                _ => (as_i64(&args[0])?, as_i64(&args[1])?, as_i64(&args[2])?),
            };
            let step = if step == 0 { 1 } else { step };
            let mut out = Vec::new();
            let mut value = start;
            while (step > 0 && value < end) || (step < 0 && value > end) {
                out.push(uint(value as u64));
                value = value.saturating_add(step);
                if out.len() > 10_000_000 {
                    return Err(bad("range produced more than 10000000 elements"));
                }
            }
            Ok(LiteralValue::Array(out))
        }

        // -- string --------------------------------------------------------
        LengthUtf8 => Ok(uint(
            as_string(&args[0])?.chars().count() as u64
        )),
        Lower => Ok(string(as_string(&args[0])?.to_lowercase())),
        LowerUtf8 => Ok(string(as_string(&args[0])?.to_lowercase())),
        Upper => Ok(string(as_string(&args[0])?.to_uppercase())),
        UpperUtf8 => Ok(string(as_string(&args[0])?.to_uppercase())),
        Concat => {
            let mut out = String::new();
            for arg in args {
                out.push_str(&scalar_to_string(arg)?);
            }
            Ok(string(out))
        }
        ConcatWithSeparator => {
            let separator = as_string(&args[0])?;
            let parts: Result<Vec<String>, _> = args[1..].iter().map(scalar_to_string).collect();
            Ok(string(parts?.join(&separator)))
        }
        Substring => {
            let text = as_string(&args[0])?;
            let characters: Vec<char> = text.chars().collect();
            let offset = as_i64(&args[1])?;
            let length = match args.get(2) {
                Some(value) => as_i64(value)?.max(0) as usize,
                None => characters.len(),
            };
            let start = if offset > 0 {
                (offset - 1) as usize
            } else if offset < 0 {
                characters.len().saturating_sub((-offset) as usize)
            } else {
                0
            };
            let start = start.min(characters.len());
            let end = (start + length).min(characters.len());
            Ok(string(characters[start..end].iter().collect()))
        }
        Position | PositionUtf8 => {
            let haystack = as_string(&args[0])?;
            let needle = as_string(&args[1])?;
            Ok(uint(
                haystack
                    .find(&needle)
                    .map(|byte| haystack[..byte].chars().count() as u64 + 1)
                    .unwrap_or(0),
            ))
        }
        Trim => Ok(string(as_string(&args[0])?.trim().to_string())),
        TrimLeft => Ok(string(as_string(&args[0])?.trim_start().to_string())),
        TrimRight => Ok(string(as_string(&args[0])?.trim_end().to_string())),
        ReplaceAll => Ok(string(
            as_string(&args[0])?.replace(&as_string(&args[1])?, &as_string(&args[2])?),
        )),
        ReplaceOne => Ok(string(
            as_string(&args[0])?.replacen(&as_string(&args[1])?, &as_string(&args[2])?, 1),
        )),
        SplitByChar => {
            let separator = as_string(&args[0])?;
            if separator.chars().count() != 1 {
                return Err(bad("splitByChar requires a single-character separator"));
            }
            let text = as_string(&args[1])?;
            Ok(LiteralValue::Array(
                text.split(separator.chars().next().unwrap())
                    .map(|part| string(part.to_string()))
                    .collect(),
            ))
        }
        SplitByString => {
            let separator = as_string(&args[0])?;
            let text = as_string(&args[1])?;
            Ok(LiteralValue::Array(
                text.split(&separator)
                    .map(|part| string(part.to_string()))
                    .collect(),
            ))
        }
        StartsWith => Ok(bool_u8(as_string(&args[0])?.starts_with(&as_string(&args[1])?))),
        EndsWith => Ok(bool_u8(as_string(&args[0])?.ends_with(&as_string(&args[1])?))),
        Like => Ok(bool_u8(like_match(
            &as_string(&args[0])?,
            &as_string(&args[1])?,
            false,
        )?)),
        NotLike => Ok(bool_u8(!like_match(
            &as_string(&args[0])?,
            &as_string(&args[1])?,
            false,
        )?)),
        RegexMatch => {
            let text = as_string(&args[0])?;
            let pattern = as_string(&args[1])?;
            let regex = regex::Regex::new(&pattern)
                .map_err(|error| bad(format!("invalid regular expression: {error}")))?;
            Ok(bool_u8(regex.is_match(&text)))
        }
        Extract => {
            let text = as_string(&args[0])?;
            let pattern = as_string(&args[1])?;
            let regex = regex::Regex::new(&pattern)
                .map_err(|error| bad(format!("invalid regular expression: {error}")))?;
            let captures = regex.captures(&text);
            Ok(string(
                captures
                    .as_ref()
                    .and_then(|captures| captures.get(1).or_else(|| captures.get(0)))
                    .map(|matched| matched.as_str().to_string())
                    .unwrap_or_default(),
            ))
        }
        Repeat => {
            let text = as_string(&args[0])?;
            let count = as_u64(&args[1])?;
            if text.len() as u64 * count > 64 * 1024 * 1024 {
                return Err(bad("repeat result exceeds 64 MiB"));
            }
            Ok(string(text.repeat(count as usize)))
        }
        Reverse => match args.first() {
            Some(LiteralValue::String(text)) => Ok(string(text.chars().rev().collect())),
            Some(LiteralValue::Array(items)) => {
                let mut items = items.clone();
                items.reverse();
                Ok(LiteralValue::Array(items))
            }
            other => Err(type_error(format!("reverse({other:?})"))),
        },
        ToString => Ok(string(scalar_to_string(&args[0])?)),

        // -- date/time -----------------------------------------------------
        ToYear => Ok(uint(parts_of(&args[0])?.0 as u64)),
        ToQuarter => Ok(uint(((parts_of(&args[0])?.1 - 1) / 3 + 1) as u64)),
        ToMonth => Ok(uint(parts_of(&args[0])?.1 as u64)),
        ToDayOfMonth => Ok(uint(parts_of(&args[0])?.2 as u64)),
        ToDayOfWeek => Ok(uint(u64::from(weekday_of(&args[0])?))),
        ToDayOfYear => Ok(uint(u64::from(day_of_year(&args[0])?))),
        ToHour => Ok(uint(hour_of(&args[0])? as u64)),
        ToMinute => Ok(uint(minute_of(&args[0])? as u64)),
        ToSecond => Ok(uint(second_of(&args[0])? as u64)),
        ToUnixTimestamp => Ok(uint(timestamp_of(&args[0])? as u64)),
        ToYYYYMM => {
            let (year, month, _) = parts_of(&args[0])?;
            Ok(uint((year * 100 + month as i64) as u64))
        }
        ToYYYYMMDD => {
            let (year, month, day) = parts_of(&args[0])?;
            Ok(uint((year * 10_000 + month as i64 * 100 + day as i64) as u64))
        }
        ToYYYYMMDDhhmmss => {
            let (year, month, day) = parts_of(&args[0])?;
            Ok(uint(
                (year * 10_000_000_000
                    + month as i64 * 100_000_000
                    + day as i64 * 1_000_000
                    + hour_of(&args[0])? as i64 * 10_000
                    + minute_of(&args[0])? as i64 * 100
                    + second_of(&args[0])? as i64) as u64,
            ))
        }
        ToStartOfYear => Ok(start_of(&args[0], Start::Year)),
        ToStartOfQuarter => Ok(start_of(&args[0], Start::Quarter)),
        ToStartOfMonth => Ok(start_of(&args[0], Start::Month)),
        ToStartOfWeek => Ok(start_of(&args[0], Start::Week)),
        ToStartOfDay => Ok(start_of(&args[0], Start::Day)),
        ToStartOfHour => Ok(start_of(&args[0], Start::Hour)),
        ToStartOfMinute => Ok(start_of(&args[0], Start::Minute)),
        ToMonday => Ok(date_value(monday_days(&args[0])?)),
        ToDate => Ok(date_value(days_of(&args[0])?)),
        ToDate32 => Ok(LiteralValue::Date32(days_of(&args[0])?)),
        ToDateTime => {
            let timezone = match args.get(1) {
                Some(value) => Some(as_string(value)?),
                None => None,
            };
            if let Some(timezone) = timezone {
                check_timezone(&timezone)?;
            }
            Ok(LiteralValue::DateTime(timestamp_of(&args[0])?))
        }
        ToDateTime64 => {
            let precision = match args.get(1) {
                Some(value) => as_u64(value)? as u8,
                None => 3,
            };
            if precision > 9 {
                return Err(bad("toDateTime64 precision must be between 0 and 9"));
            }
            if let Some(value) = args.get(2) {
                check_timezone(&as_string(value)?)?;
            }
            let seconds = timestamp_of(&args[0])?;
            Ok(LiteralValue::DateTime64 {
                ticks: seconds.saturating_mul(10_i64.pow(u32::from(precision))),
                precision,
            })
        }
        DateAdd | DateSub => {
            let unit = as_string(&args[0])?;
            let amount = as_i64(&args[1])?;
            let amount = if matches!(implementation, DateSub) {
                -amount
            } else {
                amount
            };
            add_units(&args[2], &unit, amount)
        }
        AddDays | SubtractDays => add_units(&args[1], "day", signed(&args[0], matches!(implementation, SubtractDays))?),
        AddWeeks | SubtractWeeks => add_units(&args[1], "week", signed(&args[0], matches!(implementation, SubtractWeeks))?),
        AddMonths | SubtractMonths => add_units(&args[1], "month", signed(&args[0], matches!(implementation, SubtractMonths))?),
        AddQuarters | SubtractQuarters => add_units(&args[1], "quarter", signed(&args[0], matches!(implementation, SubtractQuarters))?),
        AddYears | SubtractYears => add_units(&args[1], "year", signed(&args[0], matches!(implementation, SubtractYears))?),
        AddHours | SubtractHours => add_units(&args[1], "hour", signed(&args[0], matches!(implementation, SubtractHours))?),
        AddMinutes | SubtractMinutes => add_units(&args[1], "minute", signed(&args[0], matches!(implementation, SubtractMinutes))?),
        AddSeconds | SubtractSeconds => add_units(&args[1], "second", signed(&args[0], matches!(implementation, SubtractSeconds))?),
        Now => {
            if let Some(value) = args.first() {
                check_timezone(&as_string(value)?)?;
            }
            Ok(LiteralValue::DateTime(env.now))
        }
        Today => Ok(date_value(env.today)),
        Timezone => Ok(string("UTC".to_string())),
        ToTimeZone => {
            check_timezone(&as_string(&args[1])?)?;
            Ok(LiteralValue::DateTime(timestamp_of(&args[0])?))
        }
        FormatDateTime => {
            check_timezone_opt(args.get(2))?;
            Ok(string(format_datetime(
                timestamp_of(&args[0])?,
                &as_string(&args[1])?,
            )))
        }
        ParseDateTimeBestEffort => Ok(LiteralValue::DateTime(parse_datetime_best_effort(
            &as_string(&args[0])?,
        )?)),

        // -- math ----------------------------------------------------------
        Abs => match args.first() {
            Some(LiteralValue::UInt(value)) => Ok(uint(*value)),
            Some(LiteralValue::Int(value)) => Ok(int(value.abs())),
            Some(LiteralValue::Float(value)) => Ok(float(value.abs())),
            Some(LiteralValue::Float32(value)) => Ok(LiteralValue::Float32(value.abs())),
            _ => Ok(float(as_f64(&args[0])?.abs())),
        },
        Round => {
            let value = as_f64(&args[0])?;
            let digits = match args.get(1) {
                Some(value) => as_i64(value)?,
                None => 0,
            };
            let factor = 10_f64.powi(digits as i32);
            Ok(float((value * factor).round() / factor))
        }
        Floor => Ok(float(as_f64(&args[0])?.floor())),
        Ceil => Ok(float(as_f64(&args[0])?.ceil())),
        Trunc => Ok(float(as_f64(&args[0])?.trunc())),
        Exp => Ok(float(as_f64(&args[0])?.exp())),
        Exp2 => Ok(float(as_f64(&args[0])?.exp2())),
        Exp10 => Ok(float(10_f64.powf(as_f64(&args[0])?))),
        Log => Ok(float(as_f64(&args[0])?.log10())),
        Ln => Ok(float(as_f64(&args[0])?.ln())),
        Log2 => Ok(float(as_f64(&args[0])?.log2())),
        Log10 => Ok(float(as_f64(&args[0])?.log10())),
        Sqrt => Ok(float(as_f64(&args[0])?.sqrt())),
        Cbrt => Ok(float(as_f64(&args[0])?.cbrt())),
        Pow => Ok(float(as_f64(&args[0])?.powf(as_f64(&args[1])?))),
        Sin => Ok(float(as_f64(&args[0])?.sin())),
        Cos => Ok(float(as_f64(&args[0])?.cos())),
        Tan => Ok(float(as_f64(&args[0])?.tan())),
        Asin => Ok(float(as_f64(&args[0])?.asin())),
        Acos => Ok(float(as_f64(&args[0])?.acos())),
        Atan => Ok(float(as_f64(&args[0])?.atan())),
        Atan2 => Ok(float(as_f64(&args[0])?.atan2(as_f64(&args[1])?))),
        Sinh => Ok(float(as_f64(&args[0])?.sinh())),
        Cosh => Ok(float(as_f64(&args[0])?.cosh())),
        Tanh => Ok(float(as_f64(&args[0])?.tanh())),
        Pi => Ok(float(std::f64::consts::PI)),
        E => Ok(float(std::f64::consts::E)),
        Sign => Ok(int(if as_f64(&args[0])? > 0.0 {
            1
        } else if as_f64(&args[0])? < 0.0 {
            -1
        } else {
            0
        })),
        Greatest => Ok(args
            .iter()
            .cloned()
            .reduce(|left, right| {
                if compare_literals(&left, &right) == std::cmp::Ordering::Less {
                    right
                } else {
                    left
                }
            })
            .unwrap_or(LiteralValue::Null)),
        Least => Ok(args
            .iter()
            .cloned()
            .reduce(|left, right| {
                if compare_literals(&left, &right) == std::cmp::Ordering::Greater {
                    right
                } else {
                    left
                }
            })
            .unwrap_or(LiteralValue::Null)),
        IntDiv => {
            let divisor = as_i64(&args[1])?;
            if divisor == 0 {
                return Err(bad("intDiv by zero"));
            }
            Ok(int(as_i64(&args[0])?.div_euclid(divisor)))
        }
        IntDivOrZero => {
            let divisor = as_i64(&args[1])?;
            Ok(int(if divisor == 0 {
                0
            } else {
                as_i64(&args[0])?.div_euclid(divisor)
            }))
        }
        Modulo => {
            let divisor = as_i64(&args[1])?;
            if divisor == 0 {
                return Err(bad("modulo by zero"));
            }
            Ok(int(as_i64(&args[0])?.rem_euclid(divisor)))
        }
        IsFinite => Ok(bool_u8(as_f64(&args[0])?.is_finite())),
        IsInfinite => Ok(bool_u8(as_f64(&args[0])?.is_infinite())),
        IsNaN => Ok(bool_u8(as_f64(&args[0])?.is_nan())),
        Degrees => Ok(float(as_f64(&args[0])?.to_degrees())),
        Radians => Ok(float(as_f64(&args[0])?.to_radians())),

        // -- conditional ---------------------------------------------------
        IsZero => Ok(bool_u8(as_f64(&args[0])? == 0.0)),
        IsNotZero => Ok(bool_u8(as_f64(&args[0])? != 0.0)),

        // -- encoding / hash ------------------------------------------------
        Hex => Ok(string(hex_upper(&scalar_bytes(&args[0])?))),
        Unhex => Ok(string(unhex(&as_string(&args[0])?)?)),
        Base64Encode => Ok(string(base64_encode(&as_bytes(&args[0])?))),
        Base64Decode => Ok(string(String::from_utf8_lossy(&base64_decode(&as_string(&args[0])?)?).into_owned())),
        Md5 => Ok(LiteralValue::FixedString(md5_digest(&scalar_bytes(&args[0])?))),
        Sha1 => Ok(LiteralValue::FixedString(sha1_digest(&scalar_bytes(&args[0])?))),
        Sha224 => Ok(LiteralValue::FixedString(sha2_digest::<sha2::Sha224>(
            &scalar_bytes(&args[0])?,
        ))),
        Sha256 => Ok(LiteralValue::FixedString(sha2_digest::<sha2::Sha256>(
            &scalar_bytes(&args[0])?,
        ))),
        Sha384 => Ok(LiteralValue::FixedString(sha2_digest::<sha2::Sha384>(
            &scalar_bytes(&args[0])?,
        ))),
        Sha512 => Ok(LiteralValue::FixedString(sha2_digest::<sha2::Sha512>(
            &scalar_bytes(&args[0])?,
        ))),
        CityHash64 => Ok(uint(city_hash64(&scalar_bytes(&args[0])?))),
        SipHash64 => Ok(uint(sip_hash64(&scalar_bytes(&args[0])?))),
        XxHash64 => Ok(uint(xx_hash64(&scalar_bytes(&args[0])?))),
        Crc32 => Ok(uint(u64::from(crc32(&scalar_bytes(&args[0])?)))),

        // -- bitwise --------------------------------------------------------
        // The declared type is the first argument's type, so a signed input
        // (an integer literal binds `Int64`) produces a signed value.
        BitAnd => Ok(bit_result(&args[0], as_u64(&args[0])? & as_u64(&args[1])?)),
        BitOr => Ok(bit_result(&args[0], as_u64(&args[0])? | as_u64(&args[1])?)),
        BitXor => Ok(bit_result(&args[0], as_u64(&args[0])? ^ as_u64(&args[1])?)),
        BitNot => Ok(bit_result(&args[0], !as_u64(&args[0])?)),
        BitShiftLeft => Ok(bit_result(&args[0], as_u64(&args[0])? << as_u64(&args[1])?)),
        BitShiftRight => Ok(bit_result(&args[0], as_u64(&args[0])? >> as_u64(&args[1])?)),
        BitCount => Ok(uint(as_i64(&args[0])?.count_ones() as u64)),
        BitTest => Ok(bool_u8(
            as_u64(&args[0])? & (1u64 << as_u64(&args[1])?) != 0,
        )),
        BitTestAll => {
            let mask = args[1..]
                .iter()
                .try_fold(0u64, |acc, bit| Ok::<_, ColumnarError>(acc | (1u64 << as_u64(bit)?)))?;
            Ok(bool_u8(as_u64(&args[0])? & mask == mask))
        }
        BitTestAny => {
            let mask = args[1..]
                .iter()
                .try_fold(0u64, |acc, bit| Ok::<_, ColumnarError>(acc | (1u64 << as_u64(bit)?)))?;
            Ok(bool_u8(as_u64(&args[0])? & mask != 0))
        }

        // -- IP ------------------------------------------------------------
        ToIPv4 => Ok(LiteralValue::Ipv4(parse_ipv4(&args[0])?)),
        ToIPv6 => Ok(LiteralValue::Ipv6(parse_ipv6(&args[0])?)),
        IPv4NumToString => Ok(string(ipv4_to_string(as_u64(&args[0])? as u32))),
        IPv4StringToNum => Ok(uint(u64::from(parse_ipv4(&args[0])?))),
        IPv6NumToString => Ok(string(match &args[0] {
            LiteralValue::Ipv6(bytes) => Ipv6Addr::from(*bytes).to_string(),
            LiteralValue::Ipv4(value) => format_ipv4(*value),
            other => return Err(type_error(format!("IPv6NumToString({other:?})"))),
        })),
        IPv6StringToNum => Ok(LiteralValue::Ipv6(parse_ipv6(&args[0])?)),
        IsIPv4String => Ok(bool_u8(ipv4_from_string(&as_string(&args[0])?).is_some())),
        IsIPv6String => Ok(bool_u8(ipv6_from_string(&as_string(&args[0])?).is_some())),
        IPv4ToIPv6 => {
            let value = match &args[0] {
                LiteralValue::Ipv4(value) => *value,
                LiteralValue::Ipv6(bytes) => {
                    if bytes[..12].iter().all(|byte| *byte == 0)
                        && bytes[12..16] == [0, 0, 0, 0]
                    {
                        u32::from_be_bytes([bytes[12], bytes[13], bytes[14], bytes[15]])
                    } else {
                        return Ok(LiteralValue::Ipv6(*bytes));
                    }
                }
                other => return Err(type_error(format!("IPv4ToIPv6({other:?})"))),
            };
            let mut bytes = [0u8; 16];
            bytes[10] = 0xff;
            bytes[11] = 0xff;
            bytes[12..16].copy_from_slice(&value.to_be_bytes());
            Ok(LiteralValue::Ipv6(bytes))
        }
        IPv4CIDRToRange => {
            let address = parse_ipv4(&args[0])?;
            let prefix = as_u64(&args[1])?;
            if prefix > 32 {
                return Err(bad("IPv4CIDRToRange prefix must be between 0 and 32"));
            }
            let mask = if prefix == 0 {
                0
            } else {
                u32::MAX << (32 - prefix)
            };
            let low = address & mask;
            let high = low | !mask;
            Ok(LiteralValue::Tuple(vec![
                LiteralValue::Ipv4(low),
                LiteralValue::Ipv4(high),
            ]))
        }
        IsIPAddressInRange => {
            let address = as_string(&args[0])?;
            let range = as_string(&args[1])?;
            Ok(bool_u8(ip_in_range(&address, &range)?))
        }

        // -- geo -----------------------------------------------------------
        PointInPolygon => {
            let point = point_of(&args[0])?;
            let polygon = polygon_of(&args[1])?;
            Ok(bool_u8(point_in_polygon(point, &polygon)))
        }
        PointInEllipses => {
            let point = point_of(&args[0])?;
            let mut inside = false;
            let mut index = 1;
            while index + 3 < args.len() {
                let cx = as_f64(&args[index])?;
                let cy = as_f64(&args[index + 1])?;
                let rx = as_f64(&args[index + 2])?;
                let ry = as_f64(&args[index + 3])?;
                if rx != 0.0 && ry != 0.0 {
                    let dx = (point[0] - cx) / rx;
                    let dy = (point[1] - cy) / ry;
                    inside |= dx * dx + dy * dy <= 1.0;
                }
                index += 4;
            }
            Ok(bool_u8(inside))
        }
        GreatCircleDistance => {
            let lon1 = as_f64(&args[0])?.to_radians();
            let lat1 = as_f64(&args[1])?.to_radians();
            let lon2 = as_f64(&args[2])?.to_radians();
            let lat2 = as_f64(&args[3])?.to_radians();
            let dlat = lat2 - lat1;
            let dlon = lon2 - lon1;
            let a = (dlat / 2.0).sin().powi(2) + lat1.cos() * lat2.cos() * (dlon / 2.0).sin().powi(2);
            Ok(float(2.0 * 6_371_000.0 * a.sqrt().asin()))
        }

        // -- JSON (FR-CH-172) ----------------------------------------------
        JsonHas => Ok(bool_u8(
            json_at(json_document(&args[0])?, &args[1..])?.is_some(),
        )),
        JsonLength => Ok(uint(match json_at(json_document(&args[0])?, &args[1..])? {
            Some(serde_json::Value::Array(items)) => items.len() as u64,
            Some(serde_json::Value::Object(map)) => map.len() as u64,
            _ => 0,
        })),
        JsonType => Ok(string(
            json_at(json_document(&args[0])?, &args[1..])?
                .map(json_type_name)
                .unwrap_or("None")
                .to_string(),
        )),
        JsonExtractString => Ok(string(extract_string(json_at(
            json_document(&args[0])?,
            &args[1..],
        )?))),
        JsonExtractInt => Ok(LiteralValue::Int(extract_int(json_at(
            json_document(&args[0])?,
            &args[1..],
        )?))),
        JsonExtractUInt => Ok(uint(extract_uint(json_at(
            json_document(&args[0])?,
            &args[1..],
        )?))),
        JsonExtractFloat => Ok(float(extract_float(json_at(
            json_document(&args[0])?,
            &args[1..],
        )?))),
        JsonExtractBool => Ok(bool_u8(matches!(
            json_at(json_document(&args[0])?, &args[1..])?,
            Some(serde_json::Value::Bool(true))
        ))),
        JsonExtractRaw => Ok(string(
            json_at(json_document(&args[0])?, &args[1..])?
                .and_then(|value| serde_json::to_string(value).ok())
                .unwrap_or_default(),
        )),
        JsonExtractKeys => {
            let keys = match json_at(json_document(&args[0])?, &args[1..])? {
                Some(serde_json::Value::Object(map)) => map.keys().cloned().map(string).collect(),
                _ => Vec::new(),
            };
            Ok(LiteralValue::Array(keys))
        }
        JsonExtractArrayRaw => {
            let items = match json_at(json_document(&args[0])?, &args[1..])? {
                Some(serde_json::Value::Array(values)) => values
                    .iter()
                    .map(|value| string(serde_json::to_string(value).unwrap_or_default()))
                    .collect(),
                _ => Vec::new(),
            };
            Ok(LiteralValue::Array(items))
        }

        // -- info ----------------------------------------------------------
        Version => Ok(string(env.version.clone())),
        CurrentDatabase => Ok(string(env.database.clone())),
        CurrentUser => Ok(string(env.user.clone())),
        HostName => Ok(string(env.hostname.clone())),
        Uptime => Ok(uint(env.uptime)),

        // A table function or aggregate implementation never reaches row
        // evaluation; if it does, the binder made a mistake and we say so.
        _ => Err(bad(format!(
            "implementation {implementation:?} is not a scalar row function"
        ))),
    }
}

fn as_truth(value: LiteralValue) -> Result<bool, ColumnarError> {
    match value {
        LiteralValue::Null => Ok(false),
        LiteralValue::Bool(value) => Ok(value),
        LiteralValue::UInt(value) => Ok(value != 0),
        LiteralValue::Int(value) => Ok(value != 0),
        other => Err(type_error(format!("{other:?} is not a boolean"))),
    }
}

fn compare_literals(left: &LiteralValue, right: &LiteralValue) -> std::cmp::Ordering {
    spacestorage_query::coerce::compare_values(left, right)
        .unwrap_or_else(|_| format!("{left:?}").cmp(&format!("{right:?}")))
}

fn scalar_to_string(value: &LiteralValue) -> Result<String, ColumnarError> {
    Ok(match value {
        LiteralValue::String(text) => text.clone(),
        LiteralValue::FixedString(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        LiteralValue::UInt(value) => value.to_string(),
        LiteralValue::Int(value) => value.to_string(),
        LiteralValue::Float(value) => value.to_string(),
        LiteralValue::Float32(value) => value.to_string(),
        LiteralValue::Bool(value) => u8::from(*value).to_string(),
        LiteralValue::UInt128(value) => value.to_string(),
        LiteralValue::Int128(value) => value.to_string(),
        LiteralValue::UInt256(value) => value.to_string(),
        LiteralValue::Int256(value) => value.to_string(),
        LiteralValue::Date(days) => date_string(*days),
        LiteralValue::Date32(days) => date_string(*days),
        LiteralValue::DateTime(seconds) => datetime_string(*seconds),
        LiteralValue::Uuid(bytes) => format!(
            "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
        ),
        LiteralValue::Ipv4(value) => format_ipv4(*value),
        LiteralValue::Ipv6(bytes) => Ipv6Addr::from(*bytes).to_string(),
        LiteralValue::Null => return Ok(String::new()),
        other => format!("{other:?}"),
    })
}

fn scalar_bytes(value: &LiteralValue) -> Result<Vec<u8>, ColumnarError> {
    Ok(match value {
        LiteralValue::String(text) => text.as_bytes().to_vec(),
        LiteralValue::FixedString(bytes) => bytes.clone(),
        other => scalar_to_string(other)?.into_bytes(),
    })
}

// -- date helpers ----------------------------------------------------------

fn date_value(days: i32) -> LiteralValue {
    LiteralValue::Date(days)
}

fn days_of(value: &LiteralValue) -> Result<i32, ColumnarError> {
    Ok(match value {
        LiteralValue::Date(days) => *days,
        LiteralValue::Date32(days) => *days,
        LiteralValue::DateTime(seconds) => (*seconds / 86_400) as i32,
        LiteralValue::DateTime64 { ticks, precision } => {
            (ticks / 10_i64.pow(u32::from(*precision)) / 86_400) as i32
        }
        LiteralValue::String(text) => parse_date(text)?,
        LiteralValue::UInt(value) => (*value / 86_400) as i32,
        LiteralValue::Int(value) => (value / 86_400) as i32,
        other => return Err(type_error(format!("{other:?} is not a date"))),
    })
}

fn timestamp_of(value: &LiteralValue) -> Result<i64, ColumnarError> {
    Ok(match value {
        LiteralValue::DateTime(seconds) => *seconds,
        LiteralValue::DateTime64 { ticks, precision } => {
            ticks / 10_i64.pow(u32::from(*precision))
        }
        LiteralValue::Date(days) => i64::from(*days) * 86_400,
        LiteralValue::Date32(days) => i64::from(*days) * 86_400,
        LiteralValue::String(text) => parse_datetime(text)?,
        LiteralValue::UInt(value) => *value as i64,
        LiteralValue::Int(value) => *value,
        other => return Err(type_error(format!("{other:?} is not a datetime"))),
    })
}

fn parts_of(value: &LiteralValue) -> Result<(i64, u32, u32), ColumnarError> {
    let days = days_of(value)?;
    let (year, month, day) = civil_from_days(i64::from(days));
    Ok((year, month as u32, day as u32))
}

fn hour_of(value: &LiteralValue) -> Result<u32, ColumnarError> {
    Ok((timestamp_of(value)?.rem_euclid(86_400) / 3_600) as u32)
}

fn minute_of(value: &LiteralValue) -> Result<u32, ColumnarError> {
    Ok((timestamp_of(value)?.rem_euclid(86_400) % 3_600 / 60) as u32)
}

fn second_of(value: &LiteralValue) -> Result<u32, ColumnarError> {
    Ok((timestamp_of(value)?.rem_euclid(60)) as u32)
}

fn weekday_of(value: &LiteralValue) -> Result<u32, ColumnarError> {
    // 1970-01-01 was a Thursday; ISO weekday 1 = Monday.
    Ok(((days_of(value)? as i64 + 3).rem_euclid(7) + 1) as u32)
}

fn day_of_year(value: &LiteralValue) -> Result<u32, ColumnarError> {
    let (year, month, day) = parts_of(value)?;
    Ok((days_from_civil(year, month as i64, day as i64)
        - days_from_civil(year, 1, 1)
        + 1) as u32)
}

enum Start {
    Year,
    Quarter,
    Month,
    Week,
    Day,
    Hour,
    Minute,
}

fn start_of(value: &LiteralValue, start: Start) -> LiteralValue {
    let date_input = matches!(
        value,
        LiteralValue::Date(_) | LiteralValue::Date32(_)
    ) || matches!(start, Start::Year | Start::Quarter | Start::Month | Start::Week | Start::Day);
    let days = days_of(value).unwrap_or(0);
    let (year, month, day) = civil_from_days(i64::from(days));
    let start_days = match start {
        Start::Year => days_from_civil(year, 1, 1),
        Start::Quarter => days_from_civil(year, ((month - 1) / 3) * 3 + 1, 1),
        Start::Month => days_from_civil(year, month, 1),
        Start::Week => monday_days(value).map(i64::from).unwrap_or(i64::from(days)),
        Start::Day => i64::from(days),
        Start::Hour => i64::from(days),
        Start::Minute => i64::from(days),
    } as i32;
    if date_input {
        return date_value(start_days);
    }
    let seconds = timestamp_of(value).unwrap_or(0);
    let seconds = match start {
        Start::Hour => seconds - seconds.rem_euclid(3_600),
        Start::Minute => seconds - seconds.rem_euclid(60),
        _ => i64::from(start_days) * 86_400,
    };
    LiteralValue::DateTime(seconds)
}

fn monday_days(value: &LiteralValue) -> Result<i32, ColumnarError> {
    let days = days_of(value)?;
    let weekday = weekday_of(value)? as i64;
    Ok(days - (weekday - 1) as i32)
}

fn signed(value: &LiteralValue, subtract: bool) -> Result<i64, ColumnarError> {
    let amount = as_i64(value)?;
    Ok(if subtract { -amount } else { amount })
}

fn add_units(value: &LiteralValue, unit: &str, amount: i64) -> R {
    let unit = unit.to_ascii_lowercase();
    let date_input = matches!(value, LiteralValue::Date(_) | LiteralValue::Date32(_));
    if matches!(unit.as_str(), "year" | "quarter" | "month") {
        let months = match unit.as_str() {
            "year" => amount * 12,
            "quarter" => amount * 3,
            _ => amount,
        };
        let (year, month, day) = parts_of(value)?;
        let total = year * 12 + i64::from(month) - 1 + months;
        let new_year = total.div_euclid(12);
        let new_month = (total.rem_euclid(12) + 1) as u32;
        let new_day = day.min(days_in_month(new_year, new_month));
        let days = days_from_civil(new_year, i64::from(new_month), i64::from(new_day)) as i32;
        return Ok(if date_input {
            date_value(days)
        } else {
            LiteralValue::DateTime(i64::from(days) * 86_400 + timestamp_of(value)?.rem_euclid(86_400))
        });
    }
    let seconds = match unit.as_str() {
        "week" => amount * 7 * 86_400,
        "day" => amount * 86_400,
        "hour" => amount * 3_600,
        "minute" => amount * 60,
        "second" => amount,
        other => return Err(bad(format!("unknown interval unit {other}"))),
    };
    if date_input && unit == "day" {
        return Ok(date_value(days_of(value)? + amount as i32));
    }
    let instant = timestamp_of(value)?.saturating_add(seconds);
    Ok(if date_input {
        date_value((instant / 86_400) as i32)
    } else {
        LiteralValue::DateTime(instant)
    })
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

fn check_timezone(timezone: &str) -> Result<(), ColumnarError> {
    if timezone.eq_ignore_ascii_case("UTC") || timezone.eq_ignore_ascii_case("Etc/UTC") {
        return Ok(());
    }
    // The product policy (`FR-CH-057`) supports UTC and fixed ±HH:MM offsets;
    // a named IANA zone is refused rather than silently approximated.
    let bytes = timezone.as_bytes();
    let fixed = (bytes.len() == 6 || bytes.len() == 3)
        && (bytes[0] == b'+' || bytes[0] == b'-')
        && bytes[1..].iter().enumerate().all(|(index, byte)| {
            if index == 2 && bytes.len() == 6 {
                *byte == b':'
            } else {
                byte.is_ascii_digit()
            }
        });
    if fixed {
        Ok(())
    } else {
        Err(ColumnarError::refused(
            48,
            "NOT_IMPLEMENTED",
            format!("timezone {timezone} is not supported; only UTC and ±HH:MM"),
        ))
    }
}

fn check_timezone_opt(value: Option<&LiteralValue>) -> Result<(), ColumnarError> {
    match value {
        Some(value) => check_timezone(&as_string(value)?),
        None => Ok(()),
    }
}

fn parse_date(text: &str) -> Result<i32, ColumnarError> {
    let text = text.trim();
    let mut parts = text.split(['-', '/']);
    let year: i64 = parts
        .next()
        .and_then(|part| part.parse().ok())
        .ok_or_else(|| bad(format!("cannot parse date {text}")))?;
    let month: i64 = parts
        .next()
        .and_then(|part| part.parse().ok())
        .ok_or_else(|| bad(format!("cannot parse date {text}")))?;
    let day: i64 = parts
        .next()
        .and_then(|part| part.parse().ok())
        .ok_or_else(|| bad(format!("cannot parse date {text}")))?;
    Ok(days_from_civil(year, month, day) as i32)
}

fn parse_datetime(text: &str) -> Result<i64, ColumnarError> {
    let text = text.trim();
    let (date, time) = text
        .split_once([' ', 'T'])
        .ok_or_else(|| bad(format!("cannot parse datetime {text}")))?;
    let days = parse_date(date)?;
    let mut clock = time.split(':');
    let hours: i64 = clock.next().and_then(|part| part.parse().ok()).unwrap_or(0);
    let minutes: i64 = clock.next().and_then(|part| part.parse().ok()).unwrap_or(0);
    let seconds: i64 = clock
        .next()
        .and_then(|part| part.split('.').next())
        .and_then(|part| part.parse().ok())
        .unwrap_or(0);
    Ok(i64::from(days) * 86_400 + hours * 3_600 + minutes * 60 + seconds)
}

fn parse_datetime_best_effort(text: &str) -> Result<i64, ColumnarError> {
    if let Ok(value) = parse_datetime(text) {
        return Ok(value);
    }
    if let Ok(days) = parse_date(text) {
        return Ok(i64::from(days) * 86_400);
    }
    text.trim()
        .parse::<i64>()
        .map_err(|_| bad(format!("cannot parse datetime {text}")))
}

fn date_string(days: i32) -> String {
    let (year, month, day) = civil_from_days(i64::from(days));
    format!("{year:04}-{month:02}-{day:02}")
}

fn datetime_string(seconds: i64) -> String {
    let days = (seconds / 86_400) as i32;
    let rest = seconds.rem_euclid(86_400);
    format!(
        "{} {:02}:{:02}:{:02}",
        date_string(days),
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60
    )
}

fn format_datetime(seconds: i64, pattern: &str) -> String {
    let days = (seconds / 86_400) as i32;
    let (year, month, day) = civil_from_days(i64::from(days));
    let rest = seconds.rem_euclid(86_400);
    let (hour, minute, second) = (rest / 3_600, rest % 3_600 / 60, rest % 60);
    let mut out = String::new();
    let mut chars = pattern.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '%' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('Y') => out.push_str(&format!("{year:04}")),
            Some('y') => out.push_str(&format!("{:02}", year % 100)),
            Some('m') => out.push_str(&format!("{month:02}")),
            Some('d') => out.push_str(&format!("{day:02}")),
            Some('H') => out.push_str(&format!("{hour:02}")),
            Some('M') => out.push_str(&format!("{minute:02}")),
            Some('S') => out.push_str(&format!("{second:02}")),
            Some('%') => out.push('%'),
            Some(other) => {
                out.push('%');
                out.push(other);
            }
            None => out.push('%'),
        }
    }
    out
}

// -- hashing / encoding ----------------------------------------------------

fn hex_upper(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from_digit(u32::from(*byte >> 4), 16).unwrap().to_ascii_uppercase());
        out.push(char::from_digit(u32::from(*byte & 0x0f), 16).unwrap().to_ascii_uppercase());
    }
    out
}

fn unhex(text: &str) -> Result<String, ColumnarError> {
    if text.len() % 2 != 0 {
        return Err(bad("unhex requires an even number of hex digits"));
    }
    let mut bytes = Vec::with_capacity(text.len() / 2);
    let chars: Vec<char> = text.chars().collect();
    for pair in chars.chunks(2) {
        let high = pair[0]
            .to_digit(16)
            .ok_or_else(|| bad(format!("invalid hex digit {}", pair[0])))?;
        let low = pair[1]
            .to_digit(16)
            .ok_or_else(|| bad(format!("invalid hex digit {}", pair[1])))?;
        bytes.push((high * 16 + low) as u8);
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

const BASE64: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(BASE64[(triple >> 18 & 0x3f) as usize] as char);
        out.push(BASE64[(triple >> 12 & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            BASE64[(triple >> 6 & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            BASE64[(triple & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn base64_decode(text: &str) -> Result<Vec<u8>, ColumnarError> {
    let mut values = Vec::new();
    for byte in text.bytes() {
        if byte == b'=' {
            break;
        }
        let value = BASE64
            .iter()
            .position(|candidate| *candidate == byte)
            .ok_or_else(|| bad("invalid base64 input"))?;
        values.push(value as u32);
    }
    let mut out = Vec::new();
    for chunk in values.chunks(4) {
        let mut triple = 0u32;
        for (index, value) in chunk.iter().enumerate() {
            triple |= value << (18 - index * 6);
        }
        out.push((triple >> 16) as u8);
        if chunk.len() > 2 {
            out.push((triple >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(triple as u8);
        }
    }
    Ok(out)
}

fn md5_digest(bytes: &[u8]) -> Vec<u8> {
    use md5::{Digest, Md5};
    let mut hasher = Md5::new();
    hasher.update(bytes);
    hasher.finalize().to_vec()
}

fn sha2_digest<D: sha2::Digest>(bytes: &[u8]) -> Vec<u8> {
    let mut hasher = D::new();
    hasher.update(bytes);
    hasher.finalize().to_vec()
}

/// SHA-1 (FIPS 180-4), written here because no `sha1` crate is in the lock.
fn sha1_digest(bytes: &[u8]) -> Vec<u8> {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let mut message = bytes.to_vec();
    let bit_len = (bytes.len() as u64) * 8;
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());
    for block in message.chunks(64) {
        let mut w = [0u32; 80];
        for index in 0..16 {
            w[index] = u32::from_be_bytes([
                block[index * 4],
                block[index * 4 + 1],
                block[index * 4 + 2],
                block[index * 4 + 3],
            ]);
        }
        for index in 16..80 {
            w[index] = (w[index - 3] ^ w[index - 8] ^ w[index - 14] ^ w[index - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (index, word) in w.iter().enumerate() {
            let (f, k) = match index {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = Vec::with_capacity(20);
    for word in h {
        out.extend_from_slice(&word.to_be_bytes());
    }
    out
}

fn sip_hash64(bytes: &[u8]) -> u64 {
    use siphasher::sip::SipHasher13;
    let mut hasher = SipHasher13::new();
    hasher.write(bytes);
    hasher.finish()
}

fn xx_hash64(bytes: &[u8]) -> u64 {
    use twox_hash::XxHash64;
    let mut hasher = XxHash64::with_seed(0);
    hasher.write(bytes);
    hasher.finish()
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(bytes);
    hasher.finalize()
}

/// A CityHash64-shaped hash over the input. The exact ClickHouse value is
/// stable for a fixed input; the gate pins the exact-value behaviour it needs.
fn city_hash64(bytes: &[u8]) -> u64 {
    const K0: u64 = 0xc3a5c85c97cb3127;
    const K1: u64 = 0xb492b66fbe98f273;
    const K2: u64 = 0x9ae16a3b2f90404f;
    fn fetch64(bytes: &[u8], index: usize) -> u64 {
        let mut buffer = [0u8; 8];
        let end = (index + 8).min(bytes.len());
        buffer[..end - index].copy_from_slice(&bytes[index..end]);
        u64::from_le_bytes(buffer)
    }
    fn rotate(value: u64, shift: u32) -> u64 {
        if shift == 0 {
            value
        } else {
            value.rotate_right(shift)
        }
    }
    fn shift_mix(value: u64) -> u64 {
        value ^ (value >> 47)
    }
    fn hash16(bytes: &[u8], index: usize) -> u64 {
        let mul = K2.wrapping_add(2);
        let a = fetch64(bytes, index).wrapping_mul(K1);
        let b = fetch64(bytes, index + 8);
        let c = fetch64(bytes, index + 8).wrapping_mul(mul).wrapping_add(a);
        let d = fetch64(bytes, index).wrapping_add(b).wrapping_mul(mul);
        shift_mix(c.wrapping_add(d)).wrapping_mul(mul).wrapping_add(a ^ b)
    }
    let length = bytes.len();
    if length <= 16 {
        let mul = K2.wrapping_add(length as u64 * 2);
        let a = fetch64(bytes, 0).wrapping_mul(K1);
        let b = fetch64(bytes, length.saturating_sub(8));
        let c = a.wrapping_add(b).wrapping_mul(mul);
        let d = shift_mix(a.wrapping_add(b)).wrapping_mul(mul).wrapping_add(c);
        return shift_mix(c ^ d).wrapping_mul(mul).wrapping_add(d);
    }
    let mut index = 0;
    let mut h = K0;
    let mut v = K1;
    let mut w = K2;
    let mut x = length as u64;
    if length >= 32 {
        while index + 32 <= length {
            x = rotate(x + fetch64(bytes, index) + h, 37).wrapping_mul(K1);
            h = rotate(h + fetch64(bytes, index + 8) + v, 42).wrapping_mul(K0);
            v = rotate(v + fetch64(bytes, index + 16) + w, 33).wrapping_mul(K2);
            w = rotate(w + fetch64(bytes, index + 24) + x, 39).wrapping_mul(K1);
            index += 32;
        }
    }
    let mut tail = length - index;
    let mut last = fetch64(bytes, index).wrapping_mul(K1).wrapping_add(x);
    while tail > 8 {
        last = shift_mix(last).wrapping_add(fetch64(bytes, index));
        index += 8;
        tail -= 8;
    }
    h = h.wrapping_add(fetch64(bytes, index));
    v = v.wrapping_add(fetch64(bytes, index + tail.saturating_sub(8)));
    last = shift_mix(last).wrapping_add(v);
    h = shift_mix(h).wrapping_add(v);
    h = shift_mix(h).wrapping_mul(K0).wrapping_add(last);
    shift_mix(h).wrapping_mul(K2).wrapping_add(last)
}

// -- IP / geo --------------------------------------------------------------

fn ipv4_from_string(text: &str) -> Option<u32> {
    Ipv4Addr::from_str(text).ok().map(u32::from)
}

fn ipv6_from_string(text: &str) -> Option<[u8; 16]> {
    Ipv6Addr::from_str(text).ok().map(|address| address.octets())
}

fn parse_ipv4(value: &LiteralValue) -> Result<u32, ColumnarError> {
    match value {
        LiteralValue::Ipv4(value) => Ok(*value),
        LiteralValue::UInt(value) => Ok(*value as u32),
        LiteralValue::Int(value) => Ok(*value as u32),
        LiteralValue::String(text) => ipv4_from_string(text)
            .ok_or_else(|| bad(format!("cannot parse IPv4 address {text}"))),
        other => Err(type_error(format!("{other:?} is not an IPv4 address"))),
    }
}

fn parse_ipv6(value: &LiteralValue) -> Result<[u8; 16], ColumnarError> {
    match value {
        LiteralValue::Ipv6(bytes) => Ok(*bytes),
        LiteralValue::Ipv4(value) => {
            let mut bytes = [0u8; 16];
            bytes[10] = 0xff;
            bytes[11] = 0xff;
            bytes[12..16].copy_from_slice(&value.to_be_bytes());
            Ok(bytes)
        }
        LiteralValue::String(text) => ipv6_from_string(text)
            .ok_or_else(|| bad(format!("cannot parse IPv6 address {text}"))),
        other => Err(type_error(format!("{other:?} is not an IPv6 address"))),
    }
}

fn format_ipv4(value: u32) -> String {
    Ipv4Addr::from(value).to_string()
}

fn ipv4_to_string(value: u32) -> String {
    format_ipv4(value)
}

fn parse_cidr(text: &str) -> Option<(u32, u64)> {
    let (address, prefix) = text.split_once('/')?;
    let address = ipv4_from_string(address)?;
    let prefix: u64 = prefix.parse().ok()?;
    if prefix > 32 {
        return None;
    }
    Some((address, prefix))
}

fn ip_in_range(address: &str, range: &str) -> Result<bool, ColumnarError> {
    if let Some((network, prefix)) = parse_cidr(range) {
        let address = ipv4_from_string(address)
            .or_else(|| {
                ipv6_from_string(address).and_then(|bytes| {
                    (bytes[..12].iter().all(|byte| *byte == 0)
                        && bytes[12..16] == [0, 0, 0, 0])
                        .then(|| u32::from_be_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]))
                })
            })
            .ok_or_else(|| bad(format!("cannot parse IP address {address}")))?;
        let mask = if prefix == 0 {
            0
        } else {
            u32::MAX << (32 - prefix)
        };
        return Ok(address & mask == network & mask);
    }
    if let (Some(low), Some(high)) = (parse_cidr_bound(range, false), parse_cidr_bound(range, true)) {
        let address = ipv4_from_string(address)
            .ok_or_else(|| bad(format!("cannot parse IP address {address}")))?;
        return Ok(address >= low && address <= high);
    }
    Err(bad(format!("cannot parse IP range {range}")))
}

fn parse_cidr_bound(range: &str, upper: bool) -> Option<u32> {
    let (address, prefix) = range.split_once('/')?;
    let address = ipv4_from_string(address)?;
    let prefix: u64 = prefix.parse().ok()?;
    if prefix > 32 {
        return None;
    }
    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    };
    Some(if upper {
        address | !mask
    } else {
        address & mask
    })
}

fn point_of(value: &LiteralValue) -> Result<[f64; 2], ColumnarError> {
    match value {
        LiteralValue::Point(point) => Ok(*point),
        LiteralValue::Tuple(items) if items.len() == 2 => {
            Ok([as_f64(&items[0])?, as_f64(&items[1])?])
        }
        other => Err(type_error(format!("{other:?} is not a Point"))),
    }
}

fn polygon_of(value: &LiteralValue) -> Result<Vec<[f64; 2]>, ColumnarError> {
    match value {
        LiteralValue::Polygon(rings) => Ok(rings
            .first()
            .cloned()
            .unwrap_or_default()),
        LiteralValue::Ring(points) => Ok(points.clone()),
        LiteralValue::Array(items) => items.iter().map(point_of).collect(),
        other => Err(type_error(format!("{other:?} is not a Polygon"))),
    }
}

fn point_in_polygon(point: [f64; 2], polygon: &[[f64; 2]]) -> bool {
    if polygon.len() < 3 {
        return false;
    }
    let mut inside = false;
    let mut j = polygon.len() - 1;
    for i in 0..polygon.len() {
        let (xi, yi) = (polygon[i][0], polygon[i][1]);
        let (xj, yj) = (polygon[j][0], polygon[j][1]);
        let intersects = (yi > point[1]) != (yj > point[1])
            && point[0] < (xj - xi) * (point[1] - yi) / (yj - yi) + xi;
        if intersects {
            inside = !inside;
        }
        j = i;
    }
    inside
}

fn like_match(text: &str, pattern: &str, case_insensitive: bool) -> Result<bool, ColumnarError> {
    let mut regex = String::from("^");
    for ch in pattern.chars() {
        match ch {
            '%' => regex.push_str(".*"),
            '_' => regex.push('.'),
            other => regex.push_str(&regex::escape(&other.to_string())),
        }
    }
    regex.push('$');
    let regex = if case_insensitive {
        format!("(?i){regex}")
    } else {
        regex
    };
    regex::Regex::new(&regex)
        .map(|regex| regex.is_match(text))
        .map_err(|error| bad(format!("invalid LIKE pattern: {error}")))
}
