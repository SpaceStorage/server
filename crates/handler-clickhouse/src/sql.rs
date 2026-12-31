//! ClickHouse MergeTree SQL → engine lowering (`021` T176; FR-072/FR-074;
//! `contracts/clickhouse-mapping.md`).
//!
//! Only the time-series subset is parsed here; every other statement keeps the
//! historical `execute_sql` path unchanged (`FR-075`). The subset is:
//!
//! ```sql
//! CREATE TABLE metrics (series String, ts DateTime64(3), value Float64)
//!   ENGINE = MergeTree() PARTITION BY toYYYYMMDD(ts) ORDER BY (series, ts)
//!   TTL ts + INTERVAL 30 DAY DELETE
//! INSERT INTO metrics (series, ts, value) VALUES ('{"__name__":"cpu"}', 1000, 2.5)
//! SELECT series, ts, value FROM metrics WHERE ts BETWEEN 1000 AND 1999
//! SELECT count(value) FROM metrics WHERE ts BETWEEN 0 AND 59999
//!   GROUP BY series, toStartOfInterval(ts, INTERVAL 1 MINUTE)
//! ```
//!
//! A construct with no engine expression is refused as
//! `DialectUnsupported { dialect: "clickhouse", element }` (`FR-074`) — never a
//! silently dropped clause.

use std::collections::BTreeMap;

use spacestorage_protocol_core::DialectElementRefusal;

/// The dialect name every refusal in this module carries.
pub const DIALECT: &str = "clickhouse";

/// A declared aggregate of the ClickHouse time-series subset
/// (`contracts/clickhouse-mapping.md` §2).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ChAggregate {
    Count,
    Sum,
    Avg,
    Min,
    Max,
    Stddev,
    Stdvar,
    Quantile(f64),
}

impl ChAggregate {
    /// The engine `aggregate_window` `fn` value.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Count => "count",
            Self::Sum => "sum",
            Self::Avg => "avg",
            Self::Min => "min",
            Self::Max => "max",
            Self::Stddev => "stddev",
            Self::Stdvar => "stdvar",
            Self::Quantile(_) => "quantile",
        }
    }

    pub fn parse(expression: &str) -> Result<Self, DialectElementRefusal> {
        let text = expression.trim();
        let (name, argument) = match text.split_once('(') {
            Some((name, rest)) => (name.trim(), Some(rest.trim_end_matches(')').trim())),
            None => (text, None),
        };
        let lower = name.to_ascii_lowercase();
        match lower.as_str() {
            "count" => Ok(Self::Count),
            "sum" => Ok(Self::Sum),
            "avg" => Ok(Self::Avg),
            "min" => Ok(Self::Min),
            "max" => Ok(Self::Max),
            "stddevpop" | "stddevsamp" => Ok(Self::Stddev),
            "varpop" | "varsamp" | "stdvar" => Ok(Self::Stdvar),
            "quantile" => {
                let q = argument
                    .unwrap_or_default()
                    .split(',')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .parse::<f64>()
                    .ok()
                    .filter(|q| (0.0..=1.0).contains(q))
                    .ok_or_else(|| {
                        refuse(format!("aggregation `{text}` (quantile needs 0 <= q <= 1)"))
                    })?;
                Ok(Self::Quantile(q))
            }
            _ => Err(refuse(format!(
                "aggregation `{text}` (the declared ClickHouse set is count, sum, avg, min, max, \
                 quantile, stddevPop, stddevSamp)"
            ))),
        }
    }
}

/// A parsed ClickHouse time-series statement.
#[derive(Debug, Clone, PartialEq)]
pub enum ChStatement {
    /// `CREATE TABLE … ENGINE = MergeTree() …` → one `timeseries` container with
    /// the `mergetree` layout.
    CreateTable {
        table: String,
        partition_by: Option<String>,
        ttl_days: Option<i64>,
    },
    /// `INSERT INTO … VALUES (…)` → `append` through the shared choke point.
    Insert {
        table: String,
        rows: Vec<(BTreeMap<String, String>, i64, f64)>,
    },
    /// `SELECT … WHERE ts BETWEEN …` → `range` / `aggregate_window`.
    Select {
        table: String,
        labels: Option<BTreeMap<String, String>>,
        from: i64,
        to: i64,
        aggregate: Option<ChAggregate>,
        window_ms: Option<i64>,
        group_by: Vec<String>,
        limit: Option<u32>,
    },
}

/// Name a refused construct (`FR-074`).
fn refuse(element: impl Into<String>) -> DialectElementRefusal {
    DialectElementRefusal::new(DIALECT, element)
}

/// Whether the statement mentions the `ts` column (the time-series shape).
fn mentions_ts(upper: &str) -> bool {
    contains_word(upper, "TS")
}

/// `WORD` as a standalone token in an upper-cased statement.
fn contains_word(upper: &str, word: &str) -> bool {
    upper
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|token| token == word)
}

/// Refuse a construct with no engine expression (`contracts/clickhouse-mapping.md`
/// §3). Returns `None` for the statements the `015`/`022` advice matrix owns
/// (dictionary, materialized view, replicated engine). T224: the handler refuses
/// dictionary/materialized view with `48 NOT_IMPLEMENTED`. T228: a
/// `Replicated*` engine statement is also a MUST surface and is refused the
/// same way in the W1 path; only the synthetic `REPLICATION` protocol verb
/// stays `compat_must_not`.
pub fn refuse_inexpressible(sql: &str) -> Option<DialectElementRefusal> {
    let upper = sql.to_ascii_uppercase();
    if contains_word(&upper, "DICTGET") {
        return Some(refuse(
            "dictionary lookup (the engine has no dictionary source)",
        ));
    }
    inexpressible_element(&upper).map(refuse)
}

/// The ClickHouse `§8` construct or engine a statement asks for, if any. This is
/// the subset that must answer wire code `48 NOT_IMPLEMENTED` on both transports
/// (`T231`); the `021` dialect-only refusals (dictionary lookup, `ORDER BY`,
/// `PARTITION BY`, TTL shape) are deliberately not here and keep
/// `dialect_unsupported`.
fn inexpressible_element(upper: &str) -> Option<String> {
    if upper.contains("DICTIONARY")
        || upper.contains("MATERIALIZED VIEW")
        || upper.contains("REPLICATED")
    {
        return None;
    }
    if upper.contains("ARRAY JOIN") {
        return Some("ARRAY JOIN".into());
    }
    if contains_word(upper, "JOIN") {
        return Some("JOIN across containers (the engine has no cross-container join)".into());
    }
    if upper.contains("PREWHERE") {
        return Some("PREWHERE (not expressible as a declared filter)".into());
    }
    if contains_word(upper, "SAMPLE") {
        return Some("SAMPLE (the engine samples by index, not by SAMPLE clause)".into());
    }
    if contains_word(upper, "FINAL") {
        return Some("FINAL (dedup is the container's declared policy, not FINAL)".into());
    }
    if upper.contains(" OVER (") || upper.contains(" OVER(") {
        return Some("window function (beyond the declared aggregate set)".into());
    }
    let trimmed = upper.trim_start();
    if trimmed.starts_with("ALTER")
        && (contains_word(upper, "UPDATE") || contains_word(upper, "DELETE"))
    {
        return Some("ALTER … UPDATE/DELETE mutation (use the admin tombstone path)".into());
    }
    if let Some(engine) = declared_engine(upper) {
        if engine != "MERGETREE" {
            return Some(format!("engine {engine} (only plain MergeTree() is mapped)"));
        }
    }
    None
}

/// The ClickHouse `§8` refusal as the wire `48 NOT_IMPLEMENTED` (`T231`). The
/// message names the construct/engine and never the whole statement.
pub fn clickhouse_wire_refusal(sql: &str) -> Option<crate::dispatch::WireException> {
    let upper = sql.to_ascii_uppercase();
    inexpressible_element(&upper).map(|element| {
        crate::dispatch::WireException::new(
            48,
            "NOT_IMPLEMENTED",
            format!("{element} is not implemented in W1"),
        )
    })
}

/// The engine name after `ENGINE =`, upper-cased.
fn declared_engine(upper: &str) -> Option<&str> {
    let index = upper.find("ENGINE")?;
    let rest = &upper[index + "ENGINE".len()..];
    let eq = rest.find('=')?;
    let after = rest[eq + 1..].trim_start();
    let end = after
        .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .unwrap_or(after.len());
    let name = &after[..end];
    (!name.is_empty()).then_some(name)
}

/// Parse a ClickHouse time-series statement.
///
/// `Ok(None)` means "not a time-series statement" — the generic path owns it.
pub fn classify_timeseries(sql: &str) -> Result<Option<ChStatement>, DialectElementRefusal> {
    if let Some(refusal) = refuse_inexpressible(sql) {
        return Err(refusal);
    }
    let trimmed = sql.trim().trim_end_matches(';').trim();
    let upper = trimmed.to_ascii_uppercase();
    if upper.starts_with("CREATE TABLE") && upper.contains("MERGETREE") && mentions_ts(&upper) {
        return parse_create_table(trimmed).map(Some);
    }
    if upper.starts_with("INSERT INTO") && mentions_ts(&upper) {
        return parse_insert(trimmed).map(Some);
    }
    if upper.starts_with("SELECT") && mentions_ts(&upper) {
        return parse_select(trimmed).map(Some);
    }
    Ok(None)
}

fn parse_create_table(sql: &str) -> Result<ChStatement, DialectElementRefusal> {
    let table = ident_after(sql, "CREATE TABLE")
        .map(|table| strip_database(&table))
        .ok_or_else(|| refuse("CREATE TABLE without a name"))?;
    let upper = sql.to_ascii_uppercase();

    let order = clause_body(sql, &upper, "ORDER BY")
        .ok_or_else(|| refuse("CREATE TABLE without ORDER BY (series, ts)"))?;
    let normalized: String = order.chars().filter(|c| !c.is_whitespace()).collect();
    if normalized.to_ascii_lowercase() != "(series,ts)" {
        return Err(refuse(format!(
            "ORDER BY {order} (the part order is (series, ts))"
        )));
    }

    let partition_by = match clause_body(sql, &upper, "PARTITION BY") {
        Some(expression) => {
            let expression: String = expression.chars().filter(|c| !c.is_whitespace()).collect();
            let lower = expression.to_ascii_lowercase();
            let supported = [
                "toyyyymmdd(ts)",
                "toyyyymm(ts)",
                "tostartofday(ts)",
                "tostartofmonth(ts)",
            ];
            if !supported.contains(&lower.as_str()) {
                return Err(refuse(format!(
                    "PARTITION BY {expression} (supported: toYYYYMMDD(ts), toYYYYMM(ts), \
                     toStartOfDay(ts), toStartOfMonth(ts))"
                )));
            }
            Some(expression)
        }
        None => None,
    };

    let ttl_days = match ttl_clause(sql) {
        Ok(days) => days,
        Err(refusal) => return Err(refusal),
    };

    Ok(ChStatement::CreateTable {
        table,
        partition_by,
        ttl_days,
    })
}

/// `TTL ts + INTERVAL n DAY DELETE` → the declared retention in days.
fn ttl_clause(sql: &str) -> Result<Option<i64>, DialectElementRefusal> {
    let upper = sql.to_ascii_uppercase();
    let Some(index) = upper.find(" TTL ") else {
        return Ok(None);
    };
    let rest = &sql[index + " TTL ".len()..];
    let upper_rest = rest.to_ascii_uppercase();
    let Some(interval) = upper_rest.find("INTERVAL ") else {
        return Err(refuse(format!(
            "TTL `{}` (TTL ts + INTERVAL n DAY DELETE)",
            rest.trim()
        )));
    };
    let after = rest[interval + "INTERVAL ".len()..].trim_start();
    let mut parts = after.split_whitespace();
    let amount: i64 = parts
        .next()
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| refuse(format!("TTL interval `{}`", after.trim())))?;
    let unit = parts.next().unwrap_or_default().to_ascii_uppercase();
    if unit != "DAY" {
        return Err(refuse(format!(
            "TTL unit `{unit}` (only INTERVAL n DAY DELETE is mapped)"
        )));
    }
    if !upper_rest[interval..].contains("DELETE") {
        return Err(refuse("TTL without DELETE (expiry must be declared)"));
    }
    Ok(Some(amount))
}

fn parse_insert(sql: &str) -> Result<ChStatement, DialectElementRefusal> {
    let table = ident_after(sql, "INSERT INTO")
        .map(|table| strip_database(&table))
        .ok_or_else(|| refuse("INSERT without a table"))?;
    let columns = list_after(sql, '(', ')')?;
    let columns: Vec<String> = split_top_level(&columns, ',')
        .into_iter()
        .map(|column| column.trim().to_ascii_lowercase())
        .collect();
    let position = |name: &str| {
        columns
            .iter()
            .position(|column| column == name)
            .ok_or_else(|| refuse(format!("INSERT without a `{name}` column")))
    };
    let series_at = position("series")?;
    let ts_at = position("ts")?;
    let value_at = position("value")?;

    let upper = sql.to_ascii_uppercase();
    let values_index = upper
        .find("VALUES")
        .ok_or_else(|| refuse("INSERT without VALUES"))?;
    let body = &sql[values_index + "VALUES".len()..];
    let mut rows = Vec::new();
    for tuple in split_top_level(body, ',').into_iter() {
        let tuple = tuple.trim();
        let Some(tuple) = tuple.strip_prefix('(').and_then(|t| t.strip_suffix(')')) else {
            continue;
        };
        let values: Vec<&str> = split_top_level(tuple, ',')
            .into_iter()
            .map(str::trim)
            .collect();
        if values.len() != columns.len() {
            return Err(refuse(format!(
                "INSERT row with {} values for {} columns",
                values.len(),
                columns.len()
            )));
        }
        let labels = parse_series(values[series_at])?;
        let ts: i64 = values[ts_at]
            .trim_matches('\'')
            .parse()
            .map_err(|_| refuse(format!("ts value `{}` (epoch milliseconds)", values[ts_at])))?;
        let value: f64 = values[value_at]
            .parse()
            .map_err(|_| refuse(format!("value `{}` (a float)", values[value_at])))?;
        rows.push((labels, ts, value));
    }
    if rows.is_empty() {
        return Err(refuse("INSERT without a row"));
    }
    Ok(ChStatement::Insert { table, rows })
}

fn parse_select(sql: &str) -> Result<ChStatement, DialectElementRefusal> {
    let upper = sql.to_ascii_uppercase();
    let table = upper
        .find(" FROM ")
        .and_then(|index| first_ident(&sql[index + " FROM ".len()..]))
        .map(|table| strip_database(&table))
        .ok_or_else(|| refuse("SELECT without a table"))?;
    let select_at = upper
        .find("SELECT")
        .ok_or_else(|| refuse("SELECT keyword"))?;
    let from_at = upper
        .find(" FROM ")
        .ok_or_else(|| refuse("SELECT without FROM"))?;
    let projection = sql[select_at + "SELECT".len()..from_at].trim();
    let aggregate = aggregate_in(projection)?;

    let where_text = sql[from_at..]
        .split(|c: char| c == ';')
        .next()
        .unwrap_or_default();
    let where_upper = where_text.to_ascii_uppercase();
    let where_start = where_upper
        .find(" WHERE ")
        .map(|index| index + " WHERE ".len());
    let end = [" GROUP BY ", " ORDER BY ", " LIMIT ", " FORMAT "]
        .iter()
        .filter_map(|marker| where_upper.find(marker))
        .min()
        .unwrap_or(where_text.len());
    let clause = where_start
        .map(|start| where_text[start..end].trim())
        .ok_or_else(|| refuse("SELECT without WHERE (a ts range is required)"))?;

    let (from, to) = parse_ts_range(clause)?;
    let labels = parse_series_predicate(clause)?;

    let group_by = group_by_labels(sql, &upper);
    let window_ms = window_of(sql, &upper)?;

    if let Some(order) = clause_body(sql, &upper, "ORDER BY") {
        let normalized: String = order.chars().filter(|c| !c.is_whitespace()).collect();
        if !normalized.eq_ignore_ascii_case("ts") && !normalized.eq_ignore_ascii_case("tsDESC") {
            return Err(refuse(format!(
                "ORDER BY {order} (a time-series read is ordered by ts)"
            )));
        }
    }
    let limit = clause_body(sql, &upper, "LIMIT").and_then(|body| {
        body.split(|c: char| !c.is_ascii_digit())
            .next()
            .and_then(|digits| digits.parse::<u32>().ok())
    });

    Ok(ChStatement::Select {
        table,
        labels,
        from,
        to,
        aggregate,
        window_ms,
        group_by,
        limit,
    })
}

/// One aggregate in the projection, or `None` for a raw row read.
fn aggregate_in(projection: &str) -> Result<Option<ChAggregate>, DialectElementRefusal> {
    let expressions: Vec<&str> = split_top_level(projection, ',')
        .into_iter()
        .map(str::trim)
        .filter(|expression| !is_plain_column(expression))
        .collect();
    if expressions.len() > 1 {
        return Err(refuse(format!(
            "SELECT with {} aggregates (one aggregate per statement)",
            expressions.len()
        )));
    }
    match expressions.first() {
        Some(expression) => ChAggregate::parse(expression).map(Some),
        None => Ok(None),
    }
}

fn is_plain_column(expression: &str) -> bool {
    let lower = expression.trim().to_ascii_lowercase();
    matches!(lower.as_str(), "series" | "ts" | "value" | "*")
}

/// `WHERE ts BETWEEN a AND b` (or `ts >= a AND ts <= b`).
fn parse_ts_range(clause: &str) -> Result<(i64, i64), DialectElementRefusal> {
    let upper = clause.to_ascii_uppercase();
    if let Some(index) = upper.find("TS BETWEEN ") {
        let rest = &clause[index + "TS BETWEEN ".len()..];
        let rest_upper = &upper[index + "TS BETWEEN ".len()..];
        let and = rest_upper
            .find(" AND ")
            .ok_or_else(|| refuse("ts BETWEEN without AND"))?;
        let from: i64 = rest[..and]
            .trim()
            .trim_matches('\'')
            .parse()
            .map_err(|_| refuse("ts BETWEEN lower bound (epoch milliseconds)"))?;
        let to_text = rest[and + " AND ".len()..]
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .trim_matches('\'');
        let to: i64 = to_text
            .parse()
            .map_err(|_| refuse("ts BETWEEN upper bound (epoch milliseconds)"))?;
        return Ok((from, to.saturating_add(1)));
    }
    // `ts >= a AND ts < b`, `ts >= a AND ts <= b`, `ts > a AND ts < b`.
    let mut from = None;
    let mut to = None;
    for part in clause.split(" AND ") {
        let part_upper = part.to_ascii_uppercase();
        let trimmed = part.trim();
        if !part_upper.contains("TS ") && !part_upper.starts_with("TS") {
            continue;
        }
        let literal = trimmed
            .split(|c: char| c == '<' || c == '>' || c == '=')
            .nth(1)
            .map(str::trim)
            .unwrap_or_default()
            .trim_matches('\'');
        let Ok(value) = literal.parse::<i64>() else {
            continue;
        };
        let operator: String = trimmed
            .chars()
            .skip_while(|c| !matches!(c, '<' | '>'))
            .take_while(|c| matches!(c, '<' | '>' | '='))
            .collect();
        match operator.as_str() {
            ">=" => from = Some(value),
            ">" => from = Some(value.saturating_add(1)),
            "<" => to = Some(value),
            "<=" => to = Some(value.saturating_add(1)),
            _ => {}
        }
    }
    match (from, to) {
        (Some(from), Some(to)) if to >= from => Ok((from, to)),
        (Some(from), Some(to)) => Err(refuse(format!("ts range [{from}, {to}) is empty"))),
        _ => Err(refuse(
            "WHERE without a ts range (ts BETWEEN a AND b or ts >= a AND ts < b)",
        )),
    }
}

/// `series = '<json label object>'` from the `WHERE` clause.
fn parse_series_predicate(
    clause: &str,
) -> Result<Option<BTreeMap<String, String>>, DialectElementRefusal> {
    let upper = clause.to_ascii_uppercase();
    let Some(index) = upper.find("SERIES") else {
        return Ok(None);
    };
    let rest = clause[index + "SERIES".len()..].trim_start();
    let rest = rest
        .strip_prefix('=')
        .ok_or_else(|| refuse("series predicate (only `series = '<labels>'` is mapped)"))?
        .trim_start();
    let literal = if let Some(stripped) = rest.strip_prefix('\'') {
        let end = stripped
            .find('\'')
            .ok_or_else(|| refuse("series literal without a closing quote"))?;
        &stripped[..end]
    } else {
        rest.split_whitespace().next().unwrap_or_default()
    };
    Ok(Some(parse_series(literal)?))
}

/// Parse the JSON label object (or `k=v` pairs) a `series` literal carries.
fn parse_series(literal: &str) -> Result<BTreeMap<String, String>, DialectElementRefusal> {
    let text = literal.trim();
    let text = if text.len() >= 2 && text.starts_with('\'') && text.ends_with('\'') {
        &text[1..text.len() - 1]
    } else {
        text
    };
    let labels: BTreeMap<String, String> = if text.starts_with('{') {
        let value: serde_json::Value = serde_json::from_str(text).map_err(|error| {
            refuse(format!(
                "series literal `{text}` (a JSON label object): {error}"
            ))
        })?;
        value
            .as_object()
            .ok_or_else(|| refuse(format!("series literal `{text}` (a JSON label object)")))?
            .iter()
            .map(|(name, value)| (name.clone(), value.as_str().unwrap_or_default().to_string()))
            .collect()
    } else {
        let mut labels = BTreeMap::new();
        for pair in text.split(',') {
            if pair.trim().is_empty() {
                continue;
            }
            let (name, value) = pair
                .split_once('=')
                .ok_or_else(|| refuse(format!("series pair `{pair}` (name=value)")))?;
            labels.insert(name.trim().to_string(), value.trim().to_string());
        }
        labels
    };
    if !labels.contains_key("__name__") {
        return Err(refuse(
            "series identity without `__name__` (the metric name is part of the series identity)",
        ));
    }
    Ok(labels)
}

/// The `GROUP BY` labels, ignoring the time-bucket expression.
fn group_by_labels(sql: &str, upper: &str) -> Vec<String> {
    let Some(body) = clause_body(sql, upper, "GROUP BY") else {
        return Vec::new();
    };
    split_top_level(&body, ',')
        .into_iter()
        .map(str::trim)
        .filter(|expression| {
            let lower = expression.to_ascii_lowercase();
            lower != "series"
                && !lower.contains("ts")
                && !lower.contains("startof")
                && !lower.contains("date_trunc")
        })
        .map(|expression| expression.trim_matches('`').to_string())
        .filter(|label| !label.is_empty())
        .collect()
}

/// The bucket width a `toStartOfInterval`/`date_trunc` grouping declares.
fn window_of(sql: &str, upper: &str) -> Result<Option<i64>, DialectElementRefusal> {
    if let Some(index) = upper.find("TOSTARTOFINTERVAL") {
        let rest = &upper[index..];
        let Some(interval) = rest.find("INTERVAL ") else {
            return Err(refuse("toStartOfInterval without INTERVAL n UNIT"));
        };
        let after = &rest[interval + "INTERVAL ".len()..];
        let mut parts = after.split_whitespace();
        let amount: i64 = parts
            .next()
            .and_then(|value| value.parse().ok())
            .ok_or_else(|| refuse("toStartOfInterval amount"))?;
        let unit = parts
            .next()
            .unwrap_or_default()
            .trim_end_matches(')')
            .trim_end_matches(',');
        let unit_ms = match unit {
            "SECOND" => 1_000,
            "MINUTE" => 60_000,
            "HOUR" => 3_600_000,
            "DAY" => 86_400_000,
            other => {
                return Err(refuse(format!(
                    "toStartOfInterval unit `{other}` (SECOND/MINUTE/HOUR/DAY)"
                )));
            }
        };
        return Ok(Some(amount * unit_ms));
    }
    if let Some(index) = upper.find("DATE_TRUNC") {
        let rest = &sql[index..];
        let open = rest
            .find('(')
            .ok_or_else(|| refuse("date_trunc without an argument"))?;
        let unit = rest[open + 1..]
            .trim_start()
            .trim_start_matches('\'')
            .split('\'')
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase();
        let unit_ms = match unit.as_str() {
            "SECOND" => 1_000,
            "MINUTE" => 60_000,
            "HOUR" => 3_600_000,
            "DAY" => 86_400_000,
            other => {
                return Err(refuse(format!(
                    "date_trunc unit `{other}` (second/minute/hour/day)"
                )));
            }
        };
        return Ok(Some(unit_ms));
    }
    // A GROUP BY without an explicit bucket is refused rather than guessed.
    if upper.contains("GROUP BY") {
        return Err(refuse(
            "GROUP BY without a ts bucket (toStartOfInterval(ts, INTERVAL n UNIT) or date_trunc)",
        ));
    }
    Ok(None)
}

/// The body of `keyword …` up to the next clause keyword.
fn clause_body(sql: &str, upper: &str, keyword: &str) -> Option<String> {
    let index = upper.find(keyword)?;
    let start = index + keyword.len();
    let rest_upper = &upper[start..];
    let end = [
        " GROUP BY ",
        " ORDER BY ",
        " LIMIT ",
        " FORMAT ",
        " TTL ",
        " SETTINGS ",
    ]
    .iter()
    .filter_map(|marker| rest_upper.find(marker))
    .min()
    .unwrap_or(rest_upper.len());
    let body = sql[start..start + end].trim();
    (!body.is_empty()).then(|| body.to_string())
}

fn ident_after(sql: &str, prefix: &str) -> Option<String> {
    let upper = sql.to_ascii_uppercase();
    let start = upper.find(prefix)? + prefix.len();
    first_ident(&sql[start..])
}

fn first_ident(text: &str) -> Option<String> {
    let text = text.trim_start();
    if text.is_empty() {
        return None;
    }
    if text.starts_with('`') || text.starts_with('"') {
        let quote = text.chars().next()?;
        let end = text[1..].find(quote)? + 1;
        return Some(text[1..end].to_string());
    }
    let end = text
        .find(|c: char| c.is_whitespace() || c == '(' || c == ';' || c == ',')
        .unwrap_or(text.len());
    Some(text[..end].to_string())
}

fn strip_database(name: &str) -> String {
    name.rsplit('.').next().unwrap_or(name).trim().to_string()
}

fn list_after(sql: &str, open: char, close: char) -> Result<String, DialectElementRefusal> {
    let start = sql
        .find(open)
        .ok_or_else(|| refuse(format!("statement without `{open}`")))?;
    let end = matching(sql, start, open, close)
        .ok_or_else(|| refuse(format!("statement with an unclosed `{open}`")))?;
    Ok(sql[start + 1..end].to_string())
}

fn matching(text: &str, open_at: usize, open: char, close: char) -> Option<usize> {
    let mut depth = 0i32;
    let mut in_quote: Option<char> = None;
    for (offset, character) in text[open_at..].char_indices() {
        match in_quote {
            Some(quote) => {
                if character == quote {
                    in_quote = None;
                }
            }
            None => match character {
                '\'' | '"' => in_quote = Some(character),
                c if c == open => depth += 1,
                c if c == close => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(open_at + offset);
                    }
                }
                _ => {}
            },
        }
    }
    None
}

fn split_top_level(text: &str, separator: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut in_quote: Option<char> = None;
    let mut start = 0usize;
    for (offset, character) in text.char_indices() {
        match in_quote {
            Some(quote) => {
                if character == quote {
                    in_quote = None;
                }
            }
            None => match character {
                '\'' | '"' => in_quote = Some(character),
                '(' => depth += 1,
                ')' => depth -= 1,
                c if c == separator && depth == 0 => {
                    parts.push(&text[start..offset]);
                    start = offset + character.len_utf8();
                }
                _ => {}
            },
        }
    }
    parts.push(&text[start..]);
    parts
}

/// Where a statement belongs. The route is decided by the front ends, never by
/// a `starts_with`/`contains` guess (`025` T126 / C4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatementRoute {
    /// The `021` time-series subset owns it (`classify_timeseries` returned a
    /// statement or its own refusal).
    Timeseries,
    /// `chsql` owns it and the columnar engine executes it.
    Columnar,
    /// The historical `022`/`015` path owns it, byte-identical to before `025`.
    Legacy,
}

/// Decide a statement's owner. `classify_timeseries` is consulted first, so a
/// `021` `MergeTree` statement keeps its precedence. Only a statement it
/// declines is parsed by `chsql`, and only when a columnar engine is wired.
///
/// A statement the `021` classifier *refuses* (`Err`) is not automatically a
/// timeseries statement: a §8 refusal (`FINAL`, `ALTER … UPDATE/DELETE`,
/// non-`MergeTree` engines, `JOIN` …) names a construct the columnar front end
/// now owns. With a columnar engine wired and the front end accepting (or
/// naming its own refusal for) the statement, `chsql` takes it. The classifier's
/// own shape refusals (an unsupported `ORDER BY`/`PARTITION BY`) stay on the
/// timeseries path.
pub fn route_statement(
    sql: &str,
    columnar_available: bool,
) -> StatementRoute {
    let timeseries = classify_timeseries(sql);
    match &timeseries {
        // The `021` subset owns a statement it accepts.
        Ok(Some(_)) => return StatementRoute::Timeseries,
        Ok(None) => {}
        Err(_) => {
            // The `021` classifier also refuses its own shape (an unsupported
            // `ORDER BY`, a `PARTITION BY` outside the series subset …). Those
            // refusals stay `1000` on the timeseries path. Only a §8 construct
            // the classifier names (`FINAL`, `JOIN`, `ALTER … UPDATE/DELETE`, a
            // non-`MergeTree` engine …) can now belong to `chsql`.
            if clickhouse_wire_refusal(sql).is_none() {
                return StatementRoute::Timeseries;
            }
        }
    }
    #[cfg(feature = "clickhouse")]
    {
        if columnar_available {
            match spacestorage_chsql::parse(sql) {
                // A statement the W1 grammar accepts belongs to `chsql`.
                Ok(_) => return StatementRoute::Columnar,
                // A documented refusal (`46`/`48`/`53`/`36` …) is also a
                // ClickHouse answer: the client must see that code, not the
                // legacy dialect's error. `62` alone means the text did not
                // even look like a CH statement, so the legacy path keeps its
                // own grammar (`CREATE DATABASE`, `USE`).
                Err(error) if error.code != spacestorage_chsql::refusal::SYNTAX_ERROR => {
                    return StatementRoute::Columnar
                }
                Err(_) => {}
            }
        }
    }
    let _ = columnar_available;
    if timeseries.is_err() {
        return StatementRoute::Timeseries;
    }
    StatementRoute::Legacy
}

/// One SQL entry point for the handlers (`021` T176): the time-series subset is
/// parsed and lowered, `chsql` owns the rest once a columnar engine is wired,
/// and every other statement keeps the historical path.
pub async fn execute_sql_async(session: &mut SessionState, sql: &str) -> ClickHouseReply {
    execute_sql_with_format(session, sql, None).await
}

/// Execute a multi-statement script (`FR-CH-023`).
///
/// Every statement is parsed before the first executes: `split_statements`
/// lexes the whole script, so a syntax error anywhere refuses the batch before
/// any side effect. Execution is then sequential, and a failure stops the batch
/// — the failed reply is the last element, so no later statement runs and no
/// statement's text leaks into another result.
pub async fn execute_batch(
    session: &mut SessionState,
    statements: &[String],
    default_format: Option<spacestorage_query::columnar_ir::OutputFormat>,
) -> ClickHouseReply {
    // Validate every statement before executing any of them (`FR-CH-023`: an
    // unsupported statement anywhere in the batch refuses before partial
    // execution). Each route keeps its own validator: `chsql::parse` for the
    // columnar front end, `classify_timeseries` for the `021` subset, and the
    // historical grammar only for the statements it owns outright.
    #[cfg(feature = "clickhouse")]
    for text in statements {
        match route_statement(text, session.columnar.is_some()) {
            StatementRoute::Columnar => {
                if let Err(error) = spacestorage_chsql::parse(text) {
                    return batch_failure(ClickHouseReply::Exception(
                        crate::dispatch::WireException::new(error.code, error.name, error.message),
                    ));
                }
            }
            StatementRoute::Timeseries => {
                if let Err(refusal) = classify_timeseries(text) {
                    return batch_failure(timeseries_refusal(text, refusal));
                }
            }
            StatementRoute::Legacy => {
                // `chsql` refuses these with `62 SYNTAX_ERROR`: they are not
                // ClickHouse statements it owns. `USE` / `CREATE DATABASE` /
                // `RENAME DATABASE` still belong to the historical grammar;
                // anything else would have been a fabricated legacy answer
                // after a good statement already ran.
                if !legacy_grammar_statement(text) {
                    if let Err(error) = spacestorage_chsql::parse(text) {
                        return batch_failure(ClickHouseReply::Exception(
                            crate::dispatch::WireException::new(
                                error.code,
                                error.name,
                                error.message,
                            ),
                        ));
                    }
                }
            }
        }
    }
    let mut replies = Vec::with_capacity(statements.len());
    for text in statements {
        let reply =
            Box::pin(execute_sql_with_format(session, text, default_format)).await;
        let failed = matches!(
            reply,
            ClickHouseReply::Error { .. } | ClickHouseReply::Exception(_)
        );
        match reply {
            ClickHouseReply::Batch(nested) => replies.extend(nested),
            other => replies.push(other),
        }
        if failed {
            break;
        }
    }
    ClickHouseReply::Batch(replies)
}

/// Frame a pre-execution batch refusal as a one-element batch, so the client
/// always receives per-statement result framing (`FR-CH-023`), even when the
/// batch stopped before its first statement.
fn batch_failure(reply: ClickHouseReply) -> ClickHouseReply {
    match reply {
        ClickHouseReply::Batch(replies) => ClickHouseReply::Batch(replies),
        other => ClickHouseReply::Batch(vec![other]),
    }
}

/// The reply a `021` time-series refusal produces: the wire `48` for a
/// ClickHouse `§8` construct, the dialect refusal (`1000`) otherwise.
fn timeseries_refusal(sql: &str, refusal: DialectElementRefusal) -> ClickHouseReply {
    match clickhouse_wire_refusal(sql) {
        Some(exception) => ClickHouseReply::Exception(exception),
        None => crate::timeseries::refusal_reply(refusal),
    }
}

/// The statements the historical `022`/`015` grammar owns outright; `chsql`
/// does not parse them, so their `62` is not a batch refusal.
fn legacy_grammar_statement(sql: &str) -> bool {
    let text = sql.trim().trim_end_matches(';').trim();
    let upper = text.to_ascii_uppercase();
    upper.is_empty()
        || upper == "USE"
        || upper.starts_with("USE ")
        || upper.starts_with("CREATE DATABASE")
        || upper.starts_with("RENAME DATABASE")
}

/// `T173`: true when `sql` is a single `INSERT … FORMAT <name>` statement, so
/// the HTTP transport can attach the request body as its payload instead of
/// refusing a dual-SQL request.
pub fn is_insert_format_sql(sql: &str) -> bool {
    #[cfg(feature = "clickhouse")]
    {
        use spacestorage_chsql::ast::{InsertSource, StatementKind};
        match spacestorage_chsql::parse(sql) {
            Ok(parsed) => match &parsed.node {
                StatementKind::Insert(insert) => {
                    matches!(insert.source, InsertSource::Format { .. })
                }
                _ => false,
            },
            Err(_) => false,
        }
    }
    #[cfg(not(feature = "clickhouse"))]
    {
        let _ = sql;
        false
    }
}

/// The same entry point with the transport's default output format (`025`
/// T124/T125; HTTP `default_format`, native always `Native`).
pub async fn execute_sql_with_format(
    session: &mut SessionState,
    sql: &str,
    default_format: Option<spacestorage_query::columnar_ir::OutputFormat>,
) -> ClickHouseReply {
    execute_sql_with_payload(session, sql, default_format, None).await
}

/// The same entry point with an out-of-band payload (`025` T173). The HTTP
/// transport passes the request body here when the statement is
/// `INSERT … FORMAT <name>`; every other caller passes `None`.
pub async fn execute_sql_with_payload(
    session: &mut SessionState,
    sql: &str,
    default_format: Option<spacestorage_query::columnar_ir::OutputFormat>,
    payload: Option<&[u8]>,
) -> ClickHouseReply {
    // `FR-CH-023`: a script with more than one statement is split and executed
    // one statement at a time. Each statement keeps its own routing, plan and
    // result, so a batch is not a second execution path. A payload belongs to
    // exactly one statement, so it cannot accompany a batch.
    #[cfg(feature = "clickhouse")]
    {
        match spacestorage_chsql::split_statements(sql) {
            Ok(statements) if statements.len() > 1 => {
                if payload.is_some() {
                    return ClickHouseReply::Exception(crate::dispatch::WireException::new(
                        36,
                        "BAD_ARGUMENTS",
                        "an INSERT FORMAT payload requires exactly one statement",
                    ));
                }
                return execute_batch(session, &statements, default_format).await;
            }
            Ok(_) => {}
            // A lexer failure is reported by the single-statement path below,
            // which owns the code and span.
            Err(_) => {}
        }
    }
    match route_statement(sql, session.columnar.is_some()) {
        StatementRoute::Timeseries => match classify_timeseries(sql) {
            // `T231`: a ClickHouse `§8` construct answers `48 NOT_IMPLEMENTED`
            // on both transports; the `021` dialect-only refusals keep
            // `dialect_unsupported` (`1000`).
            Err(refusal) => timeseries_refusal(sql, refusal),
            Ok(Some(statement)) => {
                if let Err(e) = session
                    .limit_services
                    .limits()
                    .check_query_text(sql.len() as u64)
                {
                    return ClickHouseReply::Error {
                        code: "limit_exceeded".into(),
                        message: e.to_string(),
                    };
                }
                if let Some(reply) = session.refuse_data_without_registry_accept() {
                    return reply;
                }
                crate::timeseries::execute_statement(session, &statement).await
            }
            Ok(None) => execute_sql(session, sql),
        },
        StatementRoute::Columnar => {
            if let Err(e) = session
                .limit_services
                .limits()
                .check_query_text(sql.len() as u64)
            {
                return ClickHouseReply::Exception(crate::dispatch::WireException::new(
                    241,
                    "MEMORY_LIMIT_EXCEEDED",
                    e.to_string(),
                ));
            }
            if let Some(reply) = session.refuse_data_without_registry_accept() {
                return reply;
            }
            #[cfg(feature = "clickhouse")]
            {
                crate::chsql_bridge::execute(session, sql, default_format, payload).await
            }
            #[cfg(not(feature = "clickhouse"))]
            {
                let _ = (default_format, payload);
                execute_sql(session, sql)
            }
        }
        StatementRoute::Legacy => execute_sql(session, sql),
    }
}

// ---------------------------------------------------------------------------
// The historical non-time-series path (`022`/`015`), unchanged.
// ---------------------------------------------------------------------------

use crate::dispatch::{ClickHouseReply, SessionState, dispatch};

/// Map a non-time-series SQL string to dispatch; returns None if empty.
pub fn execute_sql(session: &mut SessionState, sql: &str) -> ClickHouseReply {
    let sql = sql.trim().trim_end_matches(';');
    if sql.is_empty() {
        return ClickHouseReply::Ok;
    }
    if let Err(e) = session
        .limit_services
        .limits()
        .check_query_text(sql.len() as u64)
    {
        return ClickHouseReply::Error {
            code: "limit_exceeded".into(),
            message: e.to_string(),
        };
    }
    let upper = sql.to_ascii_uppercase();
    if upper.starts_with("USE ") {
        let db = sql
            .split_whitespace()
            .nth(1)
            .map(|s| {
                s.trim_matches(|c| c == '`' || c == '"')
                    .trim_end_matches(';')
                    .to_string()
            })
            .unwrap_or_default();
        if db.is_empty() {
            return ClickHouseReply::Error {
                code: "62".into(),
                message: "missing database name".into(),
            };
        }
        if session.tenancy.is_some() {
            if let Err(err) = session.try_use_registry_namespace(&db) {
                return ClickHouseReply::Error {
                    code: if matches!(
                        err,
                        spacestorage_tenancy::TenancyError::NamespaceNotFound { .. }
                    ) {
                        "81".into()
                    } else {
                        "241".into()
                    },
                    message: err.to_string(),
                };
            }
            return ClickHouseReply::Ok;
        }
        session.namespace = db;
        return ClickHouseReply::Ok;
    }
    if !upper.starts_with("CREATE DATABASE") && !upper.starts_with("RENAME DATABASE") {
        if let Some(reply) = session.refuse_data_without_registry_accept() {
            return reply;
        }
    }
    if upper.contains("DICTIONARY") {
        return dispatch(session, "DICTIONARY", &[]);
    }
    if upper.contains("MATERIALIZED VIEW") {
        return dispatch(session, "MATERIALIZED_VIEW", &[]);
    }
    if upper.contains("REPLICATED") {
        // T228: `ReplicatedMergeTree` (and the `Replicated*` family) is an
        // engine *statement*, not the ClickHouse-native/Keeper replication
        // protocol. The `015` ceiling amendment makes product-native
        // replicated engines MUST (`spec.md:62`, FR-CH-104), so a MUST verb
        // may not answer `compat_must_not`. W4 `T183` owns path/replica
        // mapping; until then the honest answer is the named ClickHouse
        // refusal. The synthetic `REPLICATION` verb stays `MustNot`.
        return ClickHouseReply::Exception(crate::dispatch::WireException::new(
            48,
            "NOT_IMPLEMENTED",
            "ReplicatedMergeTree is a MUST surface but this wave has not built it",
        ));
    }
    if upper.contains("GROUP BY") {
        let parts: Vec<&str> = sql.split_whitespace().collect();
        let table = parts
            .iter()
            .position(|p| p.eq_ignore_ascii_case("FROM"))
            .and_then(|i| parts.get(i + 1))
            .map(|t| t.trim_matches(|c| c == '`' || c == ';'))
            .unwrap_or("t");
        let group_col = upper
            .find("GROUP BY")
            .map(|pos| {
                sql[pos + 8..]
                    .trim()
                    .split(|c: char| c.is_whitespace() || c == ',' || c == ';')
                    .next()
                    .unwrap_or("id")
                    .trim_matches(|c| c == '`' || c == '"')
            })
            .unwrap_or("id");
        return dispatch(session, "GROUP_BY", &[table, group_col, group_col]);
    }
    if upper.starts_with("CREATE") {
        if upper.starts_with("CREATE DATABASE") {
            return ClickHouseReply::Error {
                code: "server_error".into(),
                message: "CREATE DATABASE requires namespace control path".into(),
            };
        }
        let parts: Vec<&str> = sql.split_whitespace().collect();
        let table = parts
            .iter()
            .position(|p| p.eq_ignore_ascii_case("TABLE"))
            .and_then(|i| parts.get(i + 1))
            .map(|t| t.trim_matches(|c| c == '`' || c == '('))
            .unwrap_or("t");
        return dispatch(session, "CREATE", &["TABLE", table]);
    }
    if upper.starts_with("INSERT") {
        let parts: Vec<&str> = sql.split_whitespace().collect();
        let table = parts
            .iter()
            .position(|p| p.eq_ignore_ascii_case("INTO"))
            .and_then(|i| parts.get(i + 1))
            .map(|t| t.trim_matches(|c| c == '`' || c == '('))
            .unwrap_or("t");
        let (key, val) = parse_values_pair(sql).unwrap_or(("1".into(), "x".into()));
        return dispatch(session, "INSERT", &[table, &key, &val]);
    }
    if upper.starts_with("SELECT") {
        let parts: Vec<&str> = sql.split_whitespace().collect();
        let has_from = parts
            .iter()
            .any(|p| p.eq_ignore_ascii_case("FROM"));
        if !has_from {
            return ClickHouseReply::Exception(crate::dispatch::WireException::new(
                48,
                "NOT_IMPLEMENTED",
                "SELECT without FROM belongs to the columnar engine",
            ));
        }
        let table = parts
            .iter()
            .position(|p| p.eq_ignore_ascii_case("FROM"))
            .and_then(|i| parts.get(i + 1))
            .map(|t| t.trim_matches(|c| c == '`' || c == ';'))
            .unwrap_or("t");
        if let Some(pos) = upper.find("WHERE") {
            let rest = sql[pos + 5..].trim();
            let filter = rest
                .split('=')
                .nth(1)
                .map(|s| s.trim().trim_matches(|c| c == '\'' || c == '"' || c == ';'))
                .unwrap_or("");
            return dispatch(session, "SELECT_WHERE", &[table, filter]);
        }
        return dispatch(session, "SELECT", &[table]);
    }
    ClickHouseReply::Error {
        code: "48".into(),
        message: format!("NOT_IMPLEMENTED: {sql}"),
    }
}

fn parse_values_pair(sql: &str) -> Option<(String, String)> {
    let upper = sql.to_ascii_uppercase();
    let idx = upper.find("VALUES")?;
    let rest = sql[idx + 6..].trim();
    let start = rest.find('(')?;
    let end = rest.find(')')?;
    let inner = &rest[start + 1..end];
    let mut parts = inner.splitn(2, ',');
    let k = parts.next()?.trim().trim_matches(|c| c == '\'' || c == '"');
    let v = parts.next()?.trim().trim_matches(|c| c == '\'' || c == '"');
    Some((k.to_string(), v.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CREATE: &str = "CREATE TABLE metrics (series String, ts DateTime64(3), value Float64) \
                          ENGINE = MergeTree() PARTITION BY toYYYYMMDD(ts) \
                          ORDER BY (series, ts) TTL ts + INTERVAL 30 DAY DELETE";

    #[test]
    fn t169_mergetree_table_maps_and_validates_partition_order_ttl() {
        match classify_timeseries(CREATE)
            .unwrap()
            .expect("time-series table")
        {
            ChStatement::CreateTable {
                table,
                partition_by,
                ttl_days,
            } => {
                assert_eq!(table, "metrics");
                assert_eq!(partition_by.as_deref(), Some("toYYYYMMDD(ts)"));
                assert_eq!(ttl_days, Some(30));
            }
            other => panic!("{other:?}"),
        }
        let wrong_order = CREATE.replace("ORDER BY (series, ts)", "ORDER BY (ts, series)");
        let refusal = classify_timeseries(&wrong_order).unwrap_err();
        assert_eq!(refusal.dialect, "clickhouse");
        assert!(refusal.element.contains("ORDER BY"), "{}", refusal.element);

        let wrong_partition = CREATE.replace("toYYYYMMDD(ts)", "host");
        let refusal = classify_timeseries(&wrong_partition).unwrap_err();
        assert!(
            refusal.element.contains("PARTITION BY"),
            "{}",
            refusal.element
        );
    }

    #[test]
    fn t169_insert_and_between_select_parse() {
        let insert = r#"INSERT INTO metrics (series, ts, value) VALUES ('{"__name__":"cpu"}', 1000, 2.5), ('{"__name__":"cpu"}', 2000, 3.5)"#;
        match classify_timeseries(insert).unwrap().expect("insert") {
            ChStatement::Insert { table, rows } => {
                assert_eq!(table, "metrics");
                assert_eq!(rows.len(), 2);
                assert_eq!(rows[1].1, 2000);
            }
            other => panic!("{other:?}"),
        }
        let select = r#"SELECT series, ts, value FROM metrics WHERE ts BETWEEN 1000 AND 1999"#;
        match classify_timeseries(select).unwrap().expect("select") {
            ChStatement::Select {
                from,
                to,
                aggregate,
                ..
            } => {
                assert_eq!((from, to), (1000, 2000));
                assert!(aggregate.is_none());
            }
            other => panic!("{other:?}"),
        }
        let aggregate = r#"SELECT count(value) FROM metrics WHERE series = '{"__name__":"cpu"}' AND ts BETWEEN 0 AND 59999 GROUP BY series, toStartOfInterval(ts, INTERVAL 1 MINUTE)"#;
        match classify_timeseries(aggregate).unwrap().expect("aggregate") {
            ChStatement::Select {
                aggregate,
                window_ms,
                group_by,
                ..
            } => {
                assert_eq!(aggregate, Some(ChAggregate::Count));
                assert_eq!(window_ms, Some(60_000));
                assert!(
                    group_by.is_empty(),
                    "the series axe is the partition, not a label"
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn t170_every_inexpressible_construct_is_refused_naming_the_element() {
        for (sql, element) in [
            (
                "CREATE TABLE r (series String, ts DateTime64(3), value Float64) ENGINE = ReplacingMergeTree() ORDER BY (series, ts)",
                "REPLACINGMERGETREE",
            ),
            (
                "CREATE TABLE s (series String, ts DateTime64(3), value Float64) ENGINE = SummingMergeTree() ORDER BY (series, ts)",
                "SUMMINGMERGETREE",
            ),
            (
                "SELECT series, ts, value FROM metrics JOIN other ON metrics.series = other.series",
                "JOIN",
            ),
            (
                "SELECT row_number() OVER (PARTITION BY series) FROM metrics WHERE ts BETWEEN 0 AND 1",
                "window function",
            ),
            (
                "SELECT series, ts, value FROM metrics ARRAY JOIN host AS h WHERE ts BETWEEN 0 AND 1",
                "ARRAY JOIN",
            ),
            (
                "SELECT series FROM metrics FINAL WHERE ts BETWEEN 0 AND 1",
                "FINAL",
            ),
            (
                "SELECT series FROM metrics SAMPLE 0.1 WHERE ts BETWEEN 0 AND 1",
                "SAMPLE",
            ),
            (
                "SELECT series FROM metrics PREWHERE ts > 0 WHERE ts BETWEEN 0 AND 1",
                "PREWHERE",
            ),
            ("ALTER TABLE metrics UPDATE value = 0 WHERE ts > 0", "ALTER"),
            ("ALTER TABLE metrics DELETE WHERE ts > 0", "ALTER"),
        ] {
            let refusal = classify_timeseries(sql).unwrap_err();
            assert_eq!(refusal.dialect, "clickhouse", "{sql}");
            assert!(
                refusal.element.contains(element),
                "`{sql}`: expected `{element}`, got `{}`",
                refusal.element
            );
        }
    }

    #[test]
    fn use_accepts_registered_database() {
        use spacestorage_authz::Verb;
        use spacestorage_tenancy::Tenancy;
        use spacestorage_types::ContainerCatalog;
        use std::sync::{Arc, RwLock};

        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let tenancy = Arc::new(Tenancy::new());
        tenancy
            .registry
            .lock()
            .create(Verb::CLUSTER_ADMIN.bits(), "acme")
            .unwrap();
        let mut s = SessionState {
            catalog: Arc::clone(&cat),
            namespace: "demo".into(),
            profile: spacestorage_compat::DialectProfile::HandlersComplete,
            protocol: spacestorage_compat::ProtocolId::ClickHouse,
            limit_services: spacestorage_compat::LimitServices::built_in(),
            principal_hold: None,
            tenancy: Some(tenancy),
            namespace_control: None,
            connection_quota: None,
            connection_charged_namespace: None,
            principal: Some("demo".into()),
            auth: None,
            principal_namespace: None,
            registry_accepted: false,
            timeseries: None,
            admin_granted: false,
            columnar: None,
            planner: None,
            cancel: spacestorage_query::CancelToken::new(),
            read_consistency: None,
            settings: Default::default(),
            parameters: Default::default(),
        };
        match execute_sql(&mut s, "SELECT 1") {
            ClickHouseReply::Error { message, .. } => {
                assert!(message.contains("NamespaceNotFound"), "{message}");
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            execute_sql(&mut s, "USE acme"),
            ClickHouseReply::Ok
        ));
        assert!(s.registry_accepted);
        assert!(matches!(
            execute_sql(&mut s, "CREATE TABLE t (id String)"),
            ClickHouseReply::Ok
        ));
    }

    #[test]
    fn create_database_not_treated_as_create_table() {
        use spacestorage_types::ContainerCatalog;
        use std::sync::{Arc, RwLock};

        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo_native(cat);
        match execute_sql(&mut s, "CREATE DATABASE acme") {
            ClickHouseReply::Error { message, .. } => {
                assert!(message.contains("namespace control"), "{message}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn select_allowed_after_registry_accept() {
        use spacestorage_authz::Verb;
        use spacestorage_tenancy::Tenancy;
        use spacestorage_types::ContainerCatalog;
        use std::sync::{Arc, RwLock};

        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let tenancy = Arc::new(Tenancy::new());
        tenancy
            .registry
            .lock()
            .create(Verb::CLUSTER_ADMIN.bits(), "demo")
            .unwrap();
        let mut s = SessionState {
            catalog: Arc::clone(&cat),
            namespace: "demo".into(),
            profile: spacestorage_compat::DialectProfile::HandlersComplete,
            protocol: spacestorage_compat::ProtocolId::ClickHouse,
            limit_services: spacestorage_compat::LimitServices::built_in(),
            principal_hold: None,
            tenancy: Some(tenancy),
            namespace_control: None,
            connection_quota: None,
            connection_charged_namespace: None,
            principal: Some("demo".into()),
            auth: None,
            principal_namespace: None,
            registry_accepted: true,
            timeseries: None,
            admin_granted: false,
            columnar: None,
            planner: None,
            cancel: spacestorage_query::CancelToken::new(),
            read_consistency: None,
            settings: Default::default(),
            parameters: Default::default(),
        };
        assert!(matches!(
            execute_sql(&mut s, "CREATE TABLE t (id String, v String)"),
            ClickHouseReply::Ok
        ));
    }

    #[test]
    fn materialized_view_dictionary_and_replicated_engine_are_named_refusals() {
        use spacestorage_types::ContainerCatalog;
        use std::sync::{Arc, RwLock};

        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo_native(cat);
        for (sql, construct) in [
            (
                "CREATE MATERIALIZED VIEW mv ENGINE = MergeTree() AS SELECT 1",
                "MATERIALIZED VIEW",
            ),
            (
                "CREATE DICTIONARY d (id String) PRIMARY KEY id SOURCE(CLICKHOUSE()) LAYOUT(FLAT()) LIFETIME(0)",
                "DICTIONARY",
            ),
            (
                "CREATE TABLE r (id String) ENGINE = ReplicatedMergeTree('/clickhouse/tables/r', '1') ORDER BY id",
                "ReplicatedMergeTree",
            ),
        ] {
            match execute_sql(&mut s, sql) {
                ClickHouseReply::Exception(exception) => {
                    assert_eq!(exception.code, 48, "{sql}");
                    assert_eq!(exception.name, "NOT_IMPLEMENTED", "{sql}");
                    assert!(
                        exception.message.contains(construct),
                        "{sql}: {exception:?}"
                    );
                    assert!(
                        !exception.message.contains("compat_must_not"),
                        "{sql}: a MUST verb must not answer compat_must_not"
                    );
                }
                other => panic!("{sql}: {other:?}"),
            }
        }
    }

    #[test]
    fn synthetic_replication_protocol_verb_stays_must_not() {
        use spacestorage_types::ContainerCatalog;
        use std::sync::{Arc, RwLock};

        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo_native(cat);
        // T228: excluding the ClickHouse-native/Keeper *protocol* is deliberate
        // — the engine statement above is no longer routed through this verb.
        match crate::dispatch::dispatch(&mut s, "REPLICATION", &[]) {
            ClickHouseReply::Error { message, .. } => {
                assert!(
                    message.contains("compat_must_not") || message.contains("CompatMustNot"),
                    "{message}"
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn create_insert_select() {
        use spacestorage_types::ContainerCatalog;
        use std::sync::{Arc, RwLock};

        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo_native(cat);
        assert!(matches!(
            execute_sql(&mut s, "CREATE TABLE t (id String, v String)"),
            ClickHouseReply::Ok
        ));
        assert!(matches!(
            execute_sql(&mut s, "INSERT INTO t VALUES ('1','x')"),
            ClickHouseReply::Ok
        ));
        match execute_sql(&mut s, "SELECT * FROM t WHERE id = '1'") {
            ClickHouseReply::Rows(r) => assert_eq!(r.len(), 1),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn non_timeseries_sql_is_not_claimed() {
        assert!(
            classify_timeseries("CREATE TABLE t (id String, v String)")
                .unwrap()
                .is_none()
        );
        assert!(
            classify_timeseries("SELECT * FROM t WHERE id = '1'")
                .unwrap()
                .is_none()
        );
        // The advice matrix still owns these: none of them is time-series,
        // and the W1 path answers each with its own named `48` refusal.
        assert!(
            classify_timeseries("CREATE MATERIALIZED VIEW mv ENGINE = MergeTree() AS SELECT 1")
                .unwrap()
                .is_none()
        );
        assert!(classify_timeseries(
            "CREATE TABLE r (id String) ENGINE = ReplicatedMergeTree('/clickhouse/tables/r', '1') ORDER BY id"
        )
        .unwrap()
        .is_none());
        assert!(classify_timeseries(
            "CREATE TABLE r (id String) ENGINE = ReplicatedReplacingMergeTree('/clickhouse/tables/r', '1') ORDER BY id"
        )
        .unwrap()
        .is_none());
    }
}

#[cfg(all(test, feature = "clickhouse"))]
mod w1_routing_tests {
    use super::*;

    const W1: &[&str] = &[
        "CREATE TABLE t (id UInt64, s String) ENGINE = MergeTree() ORDER BY id",
        "CREATE TABLE IF NOT EXISTS t (id UInt64) ENGINE = MergeTree() ORDER BY id",
        "INSERT INTO t VALUES (1, 'a')",
        "SELECT * FROM t",
        "SELECT 1",
        "SELECT id, s FROM t WHERE id = 1 ORDER BY id LIMIT 1",
        "DROP TABLE t",
        "DROP TABLE IF EXISTS t",
        "EXPLAIN SELECT * FROM t",
    ];

    /// T126 / C4: the W1 grammar is routed by `chsql::parse`, never by a
    /// `starts_with`/`contains` guess, and `classify_timeseries` declines every
    /// one of them (so `021` has first refusal).
    #[test]
    fn clickhouse_statements_never_reach_the_starts_with_classifier() {
        for sql in W1 {
            assert!(
                matches!(classify_timeseries(sql), Ok(None)),
                "{sql} was claimed by the 021 classifier"
            );
            assert_eq!(
                route_statement(sql, true),
                StatementRoute::Columnar,
                "{sql} did not route to chsql"
            );
        }

        // Refusal rows are still routed to the CH path (parse refuses with the
        // documented code), never the legacy `starts_with` fallback.
        for sql in [
            "SELECT count(*) FROM t",
            "SELECT * FROM t GROUP BY id",
            "CREATE TABLE t (u UUID) ENGINE = MergeTree ORDER BY u",
            "ALTER TABLE t DELETE WHERE id = 1",
        ] {
            assert_ne!(
                route_statement(sql, true),
                StatementRoute::Legacy,
                "{sql} fell through to the legacy classifier"
            );
        }

        // Without a columnar engine the legacy path is unchanged.
        assert_eq!(
            route_statement("SELECT * FROM t", false),
            StatementRoute::Legacy
        );
    }

    /// T126: a `021` time-series `MergeTree` statement keeps its precedence even
    /// when a columnar engine is attached, and a `ts_*` statement never enters
    /// the ClickHouse path.
    #[test]
    fn timeseries_statements_keep_precedence_over_chsql() {
        let ts = "CREATE TABLE ts_metrics (series String, ts DateTime64(3), value Float64) \
                  ENGINE = MergeTree() PARTITION BY toYYYYMMDD(ts) ORDER BY (series, ts)";
        assert!(matches!(classify_timeseries(ts), Ok(Some(_))));
        assert_eq!(route_statement(ts, true), StatementRoute::Timeseries);
        assert_eq!(route_statement(ts, false), StatementRoute::Timeseries);
    }
}
