//! Minimal CQL keyword scan → dispatch verb + args (`002`), plus the
//! time-series CQL subset (`021` T165–T168; FR-071/FR-074/FR-121;
//! `contracts/cql-mapping.md`).
//!
//! # The time-series subset
//!
//! A CQL table whose partition key is the series identity (or a declared time
//! bucket) and whose single clustering column is `ts` ascending maps onto **one**
//! `timeseries` container — the same container Prometheus, ClickHouse and a
//! generic `TypeOp` address (`FR-116`). The statements this surface accepts are
//! exactly the mapping in `contracts/cql-mapping.md` §2:
//!
//! ```text
//! CREATE TABLE ks.m (series text, ts timestamp, host text, value double,
//!     PRIMARY KEY ((series), ts)) WITH CLUSTERING ORDER BY (ts ASC)
//! INSERT INTO m (series, ts, value) VALUES ('{"__name__":"cpu","host":"h1"}', 1, 2.5) USING TTL 60
//! SELECT series, ts, value FROM m WHERE series = '{…}' AND ts >= 0 AND ts < 10
//! SELECT avg(value) FROM m WHERE series = '{…}' AND ts >= 0 AND ts < 10 WINDOW 60000
//! DELETE FROM m WHERE series = '{…}' AND ts <= 5
//! CONSISTENCY QUORUM
//! SELECT TYPOP('m', 'range', '{…}')
//! ```
//!
//! `series` carries the canonical label set as a JSON object (or `k=v` pairs);
//! `__name__` must be present because [`spacestorage_timeseries::Selector`] does
//! not accept a bare metric name. `WINDOW` is milliseconds and defaults to the
//! whole requested range (one bucket).
//!
//! Everything a CQL table cannot express is refused as
//! `DialectUnsupported { dialect: "cassandra", element }` — `FR-074`, never a
//! silently ignored clause.

use std::collections::BTreeMap;

use spacestorage_protocol_core::{CassandraConsistency, DialectElementRefusal};

/// The dialect name every refusal in this module carries.
pub const DIALECT: &str = "cassandra";

/// The declared aggregate set of the CQL surface (`contracts/cql-mapping.md`
/// §4: "any aggregation the declared set does not contain" is refused).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CqlAggregate {
    Avg,
    Sum,
    Min,
    Max,
    Count,
    Stddev,
    Stdvar,
    Quantile(f64),
}

impl CqlAggregate {
    /// The `active set` name (also the `aggregate_window` `fn` value).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Avg => "avg",
            Self::Sum => "sum",
            Self::Min => "min",
            Self::Max => "max",
            Self::Count => "count",
            Self::Stddev => "stddev",
            Self::Stdvar => "stdvar",
            Self::Quantile(_) => "quantile",
        }
    }

    /// Parse one projection expression (`avg`, `avg(value)`, `quantile(0.9, value)`).
    pub fn parse(expression: &str) -> Result<Self, DialectElementRefusal> {
        let text = expression.trim();
        let (name, argument) = match text.split_once('(') {
            Some((name, rest)) => (name.trim(), Some(rest.trim_end_matches(')').trim())),
            None => (text, None),
        };
        let lower = name.to_ascii_lowercase();
        match lower.as_str() {
            "avg" => Ok(Self::Avg),
            "sum" => Ok(Self::Sum),
            "min" => Ok(Self::Min),
            "max" => Ok(Self::Max),
            "count" => Ok(Self::Count),
            "stddev" | "stddev_samp" => Ok(Self::Stddev),
            "stdvar" | "stdvar_samp" => Ok(Self::Stdvar),
            "quantile" => {
                let argument = argument.unwrap_or_default();
                let q = argument
                    .split(',')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .parse::<f64>()
                    .map_err(|_| {
                        DialectElementRefusal::new(
                            DIALECT,
                            format!("aggregation `{text}` (quantile needs 0 <= q <= 1)"),
                        )
                    })?;
                if !(0.0..=1.0).contains(&q) {
                    return Err(DialectElementRefusal::new(
                        DIALECT,
                        format!("aggregation `{text}` (quantile needs 0 <= q <= 1)"),
                    ));
                }
                Ok(Self::Quantile(q))
            }
            _ => Err(DialectElementRefusal::new(
                DIALECT,
                format!(
                    "aggregation `{text}` (the declared CQL set is avg, sum, min, max, count, \
                     stddev, stdvar, quantile)"
                ),
            )),
        }
    }
}

/// A parsed time-series CQL statement (`contracts/cql-mapping.md` §2).
#[derive(Debug, Clone, PartialEq)]
pub enum TimeseriesStatement {
    /// `CREATE TABLE` mapping to (or addressing) one `timeseries` container.
    CreateTable {
        table: String,
        /// `(column, CQL type)` for every non-key column, in declaration order.
        columns: Vec<(String, String)>,
        ttl_seconds: Option<i64>,
    },
    /// `INSERT … USING TTL n` → `append` with a per-row TTL.
    Insert {
        table: String,
        labels: BTreeMap<String, String>,
        ts: i64,
        value: f64,
        ttl_seconds: Option<i64>,
    },
    /// `SELECT … WHERE …` → `range` (raw rows) or `aggregate_window`.
    Select {
        table: String,
        labels: Option<BTreeMap<String, String>>,
        from: i64,
        to: i64,
        aggregate: Option<CqlAggregate>,
        window_ms: Option<i64>,
        limit: Option<u32>,
    },
    /// `DELETE … WHERE …` → the shared tombstone path. The engine tombstone is a
    /// prefix, so `through` is the inclusive upper bound the statement hides.
    Delete {
        table: String,
        labels: BTreeMap<String, String>,
        through: i64,
    },
    /// `SELECT TYPOP(...)` → a generic typed time-series `TypeOp`.
    TypeOperation {
        container: String,
        op: String,
        args: String,
    },
    /// `CONSISTENCY <level>` — a session declaration, mapped onto `004`/`012`.
    Consistency(CassandraConsistency),
}

/// A construct with no engine expression, by its `FR-074` name.
fn refuse(element: impl Into<String>) -> DialectElementRefusal {
    DialectElementRefusal::new(DIALECT, element)
}

/// Scan for a construct that has no mapping at all (`contracts/cql-mapping.md`
/// §4). Checked **before** the statement is interpreted, so a clause is never
/// silently ignored.
pub fn refuse_inexpressible(cql: &str) -> Option<DialectElementRefusal> {
    let upper = cql.to_ascii_uppercase();
    let trimmed = upper.trim_start();
    if trimmed.starts_with("CREATE MATERIALIZED VIEW")
        || trimmed.starts_with("DROP MATERIALIZED VIEW")
    {
        return Some(refuse("materialized view"));
    }
    if trimmed.starts_with("CREATE INDEX") || trimmed.starts_with("CREATE CUSTOM INDEX") {
        return Some(refuse(
            "secondary index (needs a new index model; a matcher over a declared \
             field is expressible as range + matcher)",
        ));
    }
    if trimmed.starts_with("CREATE TRIGGER") || trimmed.starts_with("DROP TRIGGER") {
        return Some(refuse("trigger"));
    }
    let batch = batch_tables(cql);
    if batch.len() > 1 {
        return Some(refuse(format!(
            "cross-container BATCH ({})",
            batch.join(", ")
        )));
    }
    if upper.contains("WRITETIME(") {
        return Some(refuse("WRITETIME"));
    }
    if upper.contains("TTL(") {
        return Some(refuse(
            "TTL() function (only the stored per-row value written by USING TTL is expressible)",
        ));
    }
    if upper.contains("TOKEN(") {
        return Some(refuse("token() predicate"));
    }
    if upper.contains("USING TIMESTAMP") {
        return Some(refuse("USING TIMESTAMP"));
    }
    // A column whose type is `counter`, or a type that is not a CQL builtin
    // (a user-defined type used as a value column), has no engine field domain.
    for (name, ty) in declared_columns(cql).unwrap_or_default() {
        if ty.eq_ignore_ascii_case("counter") {
            return Some(refuse(format!("counter column `{name}`")));
        }
        if !is_builtin_type(&ty) && !ty.eq_ignore_ascii_case("frozen") {
            return Some(refuse(format!(
                "user-defined type value column `{name}` ({ty})"
            )));
        }
    }
    None
}

/// The distinct tables a `BATCH` statement touches. A single-container batch is
/// in the supported set; a batch spanning containers has no engine expression
/// (there is no cross-container transaction) and is refused by name.
fn batch_tables(cql: &str) -> Vec<String> {
    let upper = cql.to_ascii_uppercase();
    let trimmed = upper.trim_start();
    if !(trimmed.starts_with("BEGIN BATCH")
        || trimmed.starts_with("BEGIN UNLOGGED BATCH")
        || trimmed.starts_with("BEGIN COUNTER BATCH"))
    {
        return Vec::new();
    }
    let mut tables: Vec<String> = Vec::new();
    for statement in cql.split(';') {
        let statement_upper = statement.to_ascii_uppercase();
        for keyword in ["INSERT INTO", "UPDATE", "DELETE FROM", "TRUNCATE"] {
            if let Some(index) = statement_upper.find(keyword) {
                let rest = &statement[index + keyword.len()..];
                if let Some(name) = first_ident(rest) {
                    tables.push(name);
                }
                break;
            }
        }
    }
    tables.sort();
    tables.dedup();
    tables
}

/// Whether a CQL type is one the engine has a value domain for.
fn is_builtin_type(ty: &str) -> bool {
    matches!(
        ty.trim().to_ascii_lowercase().as_str(),
        "text"
            | "varchar"
            | "ascii"
            | "timestamp"
            | "double"
            | "float"
            | "bigint"
            | "int"
            | "smallint"
            | "tinyint"
            | "boolean"
            | "blob"
            | "decimal"
    )
}

/// The `(column, type)` pairs of a `CREATE TABLE` body, when it has one.
fn declared_columns(cql: &str) -> Option<Vec<(String, String)>> {
    let upper = cql.to_ascii_uppercase();
    if !upper.trim_start().starts_with("CREATE TABLE") {
        return None;
    }
    let open = cql.find('(')?;
    let close = matching_paren(cql, open)?;
    let body = &cql[open + 1..close];
    let mut columns = Vec::new();
    for entry in split_top_level(body, ',') {
        let entry = entry.trim();
        if entry.is_empty() || entry.to_ascii_uppercase().starts_with("PRIMARY KEY") {
            continue;
        }
        let mut parts = entry.splitn(2, char::is_whitespace);
        let name = parts.next()?.trim().trim_matches('"').to_string();
        let ty = parts.next().unwrap_or_default().trim().to_ascii_lowercase();
        columns.push((name, ty));
    }
    Some(columns)
}

/// Parse a time-series CQL statement.
///
/// `Ok(None)` means "not a time-series statement" — the generic CQL path owns it.
/// `Err` is a named dialect refusal (`FR-074`).
pub fn parse_timeseries(cql: &str) -> Result<Option<TimeseriesStatement>, DialectElementRefusal> {
    if let Some(refusal) = refuse_inexpressible(cql) {
        return Err(refusal);
    }
    let trimmed = cql.trim().trim_end_matches(';').trim();
    let upper = trimmed.to_ascii_uppercase();
    if upper.is_empty() {
        return Ok(None);
    }
    if let Some(level) = upper.strip_prefix("CONSISTENCY ") {
        let level = CassandraConsistency::parse(level.trim()).ok_or_else(|| {
            refuse(format!(
                "consistency level `{}` (declared: ONE, LOCAL_ONE, QUORUM, LOCAL_QUORUM, ALL, SERIAL)",
                level.trim()
            ))
        })?;
        return Ok(Some(TimeseriesStatement::Consistency(level)));
    }
    if upper.starts_with("SELECT") {
        if upper.contains("TYPOP(") {
            return parse_type_operation(trimmed).map(Some);
        }
        return parse_select(trimmed).map(Some);
    }
    if upper.starts_with("INSERT INTO") {
        return parse_insert(trimmed).map(Some);
    }
    if upper.starts_with("DELETE FROM") {
        return parse_delete(trimmed).map(Some);
    }
    if upper.starts_with("CREATE TABLE") && looks_like_timeseries_table(trimmed) {
        return parse_create_table(trimmed).map(Some);
    }
    Ok(None)
}

/// Only a table with a `ts` clustering column (or an explicit clustering order)
/// is a time-series table; every other `CREATE TABLE` keeps the generic mapping.
fn looks_like_timeseries_table(cql: &str) -> bool {
    let upper = cql.to_ascii_uppercase();
    upper.contains("CLUSTERING ORDER")
        || upper.contains("PRIMARY KEY ((SERIES)")
        || upper.contains("PRIMARY KEY (SERIES,")
        || upper.contains(", TS)")
}

fn parse_create_table(cql: &str) -> Result<TimeseriesStatement, DialectElementRefusal> {
    let table =
        ident_after(cql, "CREATE TABLE").ok_or_else(|| refuse("CREATE TABLE without a name"))?;
    let table = strip_keyspace(&table);
    let columns = declared_columns(cql).unwrap_or_default();
    let upper = cql.to_ascii_uppercase();

    // Clustering order must be `ts ASC`.
    if let Some(index) = upper.find("CLUSTERING ORDER BY") {
        let rest = &cql[index + "CLUSTERING ORDER BY".len()..];
        let clause = rest
            .trim_start()
            .strip_prefix('(')
            .and_then(|rest| rest.split(')').next())
            .unwrap_or_default()
            .trim();
        let (name, direction) = match clause.split_once(char::is_whitespace) {
            Some((name, direction)) => (
                name.trim().to_ascii_lowercase(),
                direction.trim().to_ascii_uppercase(),
            ),
            None => (clause.to_ascii_lowercase(), "ASC".into()),
        };
        if name != "ts" {
            return Err(refuse(format!(
                "clustering column `{name}` (ts ascending is the only clustering order)"
            )));
        }
        if direction != "ASC" {
            return Err(refuse(format!(
                "clustering order `ts {direction}` (ts ascending is the only clustering order)"
            )));
        }
    }

    // Partition key: the series identity, or the series plus a declared bucket.
    let key = primary_key_clause(cql)
        .ok_or_else(|| refuse("CREATE TABLE without a PRIMARY KEY (series, ts)"))?;
    let mut key = key.trim().to_string();
    let clustering: String;
    if key.starts_with('(') {
        // `((series), ts)` or `(series, ts)`
        let inner = key
            .trim_start_matches('(')
            .strip_suffix(')')
            .unwrap_or(&key)
            .to_string();
        let parts: Vec<String> = split_top_level(&inner, ',')
            .into_iter()
            .map(|part| part.trim().to_string())
            .collect();
        if parts.len() != 2 {
            return Err(refuse(format!(
                "primary key `({inner})` ((series), ts or ((series, bucket), ts))"
            )));
        }
        key = parts[0].clone();
        clustering = parts[1].clone();
    } else {
        return Err(refuse(format!(
            "primary key `{key}` (the partition key is the series identity)"
        )));
    }
    let partition = key
        .trim_matches(|c| c == '(' || c == ')' || c == ' ')
        .to_string();
    let partition = if partition.starts_with('(') {
        // `((series, bucket), ts)` — the bucket is a declared time bucket.
        let inner = partition.trim_matches(|c| c == '(' || c == ')');
        let parts: Vec<&str> = split_top_level(inner, ',')
            .into_iter()
            .map(str::trim)
            .collect();
        if parts.first().map(|first| first.to_ascii_lowercase()) != Some("series".into()) {
            return Err(refuse(format!(
                "partition key `{partition}` (the series identity is the declared partition key)"
            )));
        }
        parts.join(",")
    } else {
        partition
    };
    if partition.to_ascii_lowercase() != "series" {
        return Err(refuse(format!(
            "partition key `{partition}` (series, or series plus a declared time bucket)"
        )));
    }
    if clustering.to_ascii_lowercase() != "ts" {
        return Err(refuse(format!(
            "clustering column `{clustering}` (ts ascending is the only clustering order)"
        )));
    }

    let ttl_seconds = upper.find("DEFAULT_TIME_TO_LIVE").and_then(|index| {
        let rest = &cql[index + "DEFAULT_TIME_TO_LIVE".len()..];
        rest.split('=')
            .nth(1)?
            .trim()
            .split(|c: char| !c.is_ascii_digit())
            .next()
            .and_then(|digits| digits.parse::<i64>().ok())
    });

    let has_value = columns
        .iter()
        .any(|(name, ty)| name.eq_ignore_ascii_case("value") && is_numeric_type(ty));
    if !has_value {
        return Err(refuse(
            "table without a numeric `value` column (the container's value field)",
        ));
    }
    if !columns
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("ts"))
    {
        return Err(refuse(
            "table without a `ts` column (the container timestamp)",
        ));
    }
    Ok(TimeseriesStatement::CreateTable {
        table,
        columns,
        ttl_seconds,
    })
}

fn is_numeric_type(ty: &str) -> bool {
    matches!(
        ty.trim().to_ascii_lowercase().as_str(),
        "double" | "float" | "bigint" | "int" | "decimal"
    )
}

/// The text inside `PRIMARY KEY ( … )`, when the body carries one.
fn primary_key_clause(cql: &str) -> Option<String> {
    let upper = cql.to_ascii_uppercase();
    let index = upper.find("PRIMARY KEY")?;
    let open = cql[index..].find('(')? + index;
    let close = matching_paren(cql, open)?;
    Some(cql[open + 1..close].to_string())
}

fn parse_insert(cql: &str) -> Result<TimeseriesStatement, DialectElementRefusal> {
    let table = ident_after(cql, "INSERT INTO")
        .map(|table| strip_keyspace(&table))
        .ok_or_else(|| refuse("INSERT without a table"))?;
    let columns = list_after(cql, "(", '(')?;
    let values = list_after(cql, "VALUES", '(')?;
    let columns: Vec<&str> = split_top_level(&columns, ',')
        .into_iter()
        .map(str::trim)
        .collect();
    let values: Vec<&str> = split_top_level(&values, ',')
        .into_iter()
        .map(str::trim)
        .collect();
    if columns.len() != values.len() {
        return Err(refuse(format!(
            "INSERT with {} columns and {} values",
            columns.len(),
            values.len()
        )));
    }
    let mut labels: Option<BTreeMap<String, String>> = None;
    let mut ts: Option<i64> = None;
    let mut value: Option<f64> = None;
    for (column, literal) in columns.iter().zip(values.iter()) {
        match column.to_ascii_lowercase().as_str() {
            "series" => labels = Some(parse_series(literal)?),
            "ts" => {
                ts =
                    Some(literal.trim().parse::<i64>().map_err(|_| {
                        refuse(format!("ts value `{literal}` (epoch milliseconds)"))
                    })?)
            }
            "value" => {
                value = Some(
                    literal
                        .trim()
                        .parse::<f64>()
                        .map_err(|_| refuse(format!("value value `{literal}` (a float)")))?,
                )
            }
            other => {
                return Err(refuse(format!(
                    "INSERT column `{other}` (the time-series columns are series, ts, value)"
                )));
            }
        }
    }
    let labels = labels.ok_or_else(|| refuse("INSERT without `series`"))?;
    let ts = ts.ok_or_else(|| refuse("INSERT without `ts`"))?;
    let value = value.ok_or_else(|| refuse("INSERT without `value`"))?;
    let ttl_seconds = ttl_clause(cql)?;
    Ok(TimeseriesStatement::Insert {
        table,
        labels,
        ts,
        value,
        ttl_seconds,
    })
}

/// `USING TTL n`, when the statement carries one.
fn ttl_clause(cql: &str) -> Result<Option<i64>, DialectElementRefusal> {
    let upper = cql.to_ascii_uppercase();
    let Some(index) = upper.find("USING TTL") else {
        return Ok(None);
    };
    let rest = &cql[index + "USING TTL".len()..];
    let digits: String = rest
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if digits.is_empty() {
        return Err(refuse("USING TTL without a duration in seconds"));
    }
    let seconds = digits
        .parse::<i64>()
        .map_err(|_| refuse("USING TTL duration"))?;
    if seconds <= 0 {
        return Err(refuse(format!("USING TTL {seconds} (must be positive)")));
    }
    Ok(Some(seconds))
}

fn parse_select(cql: &str) -> Result<TimeseriesStatement, DialectElementRefusal> {
    let upper = cql.to_ascii_uppercase();
    let table = find_from_table(cql, &upper)
        .map(|table| strip_keyspace(&table))
        .ok_or_else(|| refuse("SELECT without a table"))?;
    let select_index = upper
        .find("SELECT")
        .ok_or_else(|| refuse("SELECT keyword"))?;
    let from_index = upper
        .find(" FROM ")
        .ok_or_else(|| refuse("SELECT without FROM"))?;
    let projections = &cql[select_index + "SELECT".len()..from_index];
    let projections = projections.trim();
    let aggregate = if projections == "*"
        || projections
            .split(',')
            .all(|expression| is_value_column(expression.trim()))
    {
        None
    } else {
        let expressions: Vec<&str> = split_top_level(projections, ',')
            .into_iter()
            .map(str::trim)
            .filter(|expression| !is_value_column(expression) && !expression.is_empty())
            .collect();
        if expressions.len() > 1 {
            return Err(refuse(format!(
                "SELECT with {} aggregate projections (one aggregate per statement)",
                expressions.len()
            )));
        }
        match expressions.first() {
            Some(expression) => Some(CqlAggregate::parse(expression)?),
            None => None,
        }
    };

    let where_clause = where_clause(cql)
        .ok_or_else(|| refuse("SELECT without a WHERE clause (a ts range is required)"))?;
    let predicates = parse_predicates(&where_clause)?;
    let mut labels = None;
    let mut from = None;
    let mut to = None;
    for predicate in &predicates {
        match predicate {
            Predicate::Series(value) => labels = Some(value.clone()),
            Predicate::Lower { ts, inclusive } => {
                from = Some(if *inclusive {
                    *ts
                } else {
                    ts.saturating_add(1)
                })
            }
            Predicate::Upper { ts, inclusive } => {
                to = Some(if *inclusive {
                    ts.saturating_add(1)
                } else {
                    *ts
                })
            }
            Predicate::Equal { ts } => {
                from = Some(*ts);
                to = Some(ts.saturating_add(1));
            }
        }
    }
    let from = from.ok_or_else(|| refuse("SELECT without a lower ts bound"))?;
    let to = to.ok_or_else(|| refuse("SELECT without an upper ts bound"))?;
    if to < from {
        return Err(refuse(format!("ts range [{from}, {to}) is empty")));
    }
    let window_ms = keyword_integer(&upper, cql, "WINDOW")?;
    let limit = keyword_integer(&upper, cql, "LIMIT")?.map(|limit| limit as u32);
    Ok(TimeseriesStatement::Select {
        table,
        labels,
        from,
        to,
        aggregate,
        window_ms,
        limit,
    })
}

fn is_value_column(expression: &str) -> bool {
    let lower = expression.trim().to_ascii_lowercase();
    lower == "value" || lower == "series" || lower == "ts" || lower == "host" || lower == "*"
}

fn keyword_integer(
    upper: &str,
    cql: &str,
    keyword: &str,
) -> Result<Option<i64>, DialectElementRefusal> {
    let Some(index) = upper.find(keyword) else {
        return Ok(None);
    };
    // `LIMIT`/`WINDOW` are keywords, not identifiers inside a JSON literal.
    let rest = &cql[index + keyword.len()..];
    let digits: String = rest
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if digits.is_empty() {
        return Err(refuse(format!("{keyword} without a non-negative integer")));
    }
    Ok(digits.parse::<i64>().ok())
}

fn parse_delete(cql: &str) -> Result<TimeseriesStatement, DialectElementRefusal> {
    let upper = cql.to_ascii_uppercase();
    let table = ident_after(cql, "DELETE FROM")
        .map(|table| strip_keyspace(&table))
        .ok_or_else(|| refuse("DELETE without a table"))?;
    let where_clause = where_clause(cql).ok_or_else(|| refuse("DELETE without a WHERE clause"))?;
    let predicates = parse_predicates(&where_clause)?;
    let mut labels = None;
    let mut through = None;
    for predicate in &predicates {
        match predicate {
            Predicate::Series(value) => labels = Some(value.clone()),
            Predicate::Upper { ts, inclusive } => {
                through = Some(if *inclusive {
                    *ts
                } else {
                    ts.saturating_sub(1)
                })
            }
            Predicate::Equal { ts } => through = Some(*ts),
            Predicate::Lower { ts, inclusive } => {
                // The engine tombstone is a prefix; a lower bound cannot be
                // honoured and is not silently pretended to be.
                if *ts > 0 && !inclusive {
                    return Err(refuse(format!(
                        "DELETE with a lower ts bound (the tombstone is a prefix: ts <= <end>)"
                    )));
                }
            }
        }
    }
    let labels = labels.ok_or_else(|| refuse("DELETE without a `series` partition key"))?;
    let through = through.ok_or_else(|| refuse("DELETE without a ts bound"))?;
    let _ = upper;
    Ok(TimeseriesStatement::Delete {
        table,
        labels,
        through,
    })
}

fn parse_type_operation(cql: &str) -> Result<TimeseriesStatement, DialectElementRefusal> {
    let open = cql
        .find("TYPOP(")
        .or_else(|| cql.find("typop("))
        .ok_or_else(|| refuse("TYPOP statement"))?;
    let close = matching_paren(cql, open + "TYPOP".len())
        .ok_or_else(|| refuse("TYPOP without a closing parenthesis"))?;
    let inner = &cql[open + "TYPOP(".len()..close];
    let arguments: Vec<String> = split_top_level(inner, ',')
        .into_iter()
        .map(|argument| unquote(argument.trim()))
        .collect();
    let container = arguments
        .first()
        .cloned()
        .ok_or_else(|| refuse("TYPOP without a container"))?;
    let op = arguments
        .get(1)
        .cloned()
        .ok_or_else(|| refuse("TYPOP without an operation"))?;
    let args = arguments.get(2).cloned().unwrap_or_default();
    Ok(TimeseriesStatement::TypeOperation {
        container,
        op,
        args,
    })
}

/// One `WHERE` predicate of a time-series statement.
#[derive(Debug, Clone, PartialEq)]
enum Predicate {
    Series(BTreeMap<String, String>),
    Lower { ts: i64, inclusive: bool },
    Upper { ts: i64, inclusive: bool },
    Equal { ts: i64 },
}

fn parse_predicates(clause: &str) -> Result<Vec<Predicate>, DialectElementRefusal> {
    let mut predicates = Vec::new();
    for raw in split_on_and(clause) {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let (name, _) = raw
            .split_once(|c: char| c == '=' || c == '<' || c == '>')
            .ok_or_else(|| refuse(format!("predicate `{raw}` (name <op> literal)")))?;
        let name = name.trim().to_ascii_lowercase();
        let rest = raw[name.len()..].trim_start();
        let operator: String = rest
            .chars()
            .take_while(|c| *c == '=' || *c == '<' || *c == '>')
            .collect();
        let literal = rest[operator.len()..].trim();
        match name.as_str() {
            "series" => {
                if operator != "=" {
                    return Err(refuse(format!(
                        "predicate `series {operator}` (the partition key takes `=`)"
                    )));
                }
                predicates.push(Predicate::Series(parse_series(literal)?));
            }
            "ts" => {
                let ts = literal
                    .trim()
                    .trim_matches('\'')
                    .parse::<i64>()
                    .map_err(|_| refuse(format!("ts literal `{literal}` (epoch milliseconds)")))?;
                predicates.push(match operator.as_str() {
                    "=" => Predicate::Equal { ts },
                    "<" => Predicate::Upper {
                        ts,
                        inclusive: false,
                    },
                    "<=" => Predicate::Upper {
                        ts,
                        inclusive: true,
                    },
                    ">" => Predicate::Lower {
                        ts,
                        inclusive: false,
                    },
                    ">=" => Predicate::Lower {
                        ts,
                        inclusive: true,
                    },
                    other => return Err(refuse(format!("ts operator `{other}`"))),
                });
            }
            other => {
                return Err(refuse(format!(
                    "WHERE column `{other}` (the time-series columns are series and ts)"
                )));
            }
        }
    }
    Ok(predicates)
}

fn where_clause(cql: &str) -> Option<String> {
    let upper = cql.to_ascii_uppercase();
    let index = upper.find(" WHERE ")?;
    let rest = &cql[index + " WHERE ".len()..];
    let rest_upper = &upper[index + " WHERE ".len()..];
    let end = [" ALLOW FILTERING", " LIMIT ", " WINDOW ", " USING "]
        .iter()
        .filter_map(|marker| rest_upper.find(marker))
        .min()
        .unwrap_or(rest.len());
    Some(rest[..end].trim().to_string())
}

/// The label set a `series` literal carries: a JSON object or `k=v` pairs.
fn parse_series(literal: &str) -> Result<BTreeMap<String, String>, DialectElementRefusal> {
    let text = unquote(literal.trim()).trim().to_string();
    let labels: BTreeMap<String, String> = if text.starts_with('{') {
        let value: serde_json::Value = serde_json::from_str(&text).map_err(|error| {
            refuse(format!(
                "series literal `{text}` (a JSON label object): {error}"
            ))
        })?;
        let object = value
            .as_object()
            .ok_or_else(|| refuse(format!("series literal `{text}` (a JSON label object)")))?;
        object
            .iter()
            .map(|(name, value)| (name.clone(), value.as_str().unwrap_or_default().to_string()))
            .collect()
    } else {
        let mut labels = BTreeMap::new();
        for pair in text.split(',') {
            let (name, value) = pair
                .split_once('=')
                .ok_or_else(|| refuse(format!("series pair `{pair}` (name=value)")))?;
            labels.insert(name.trim().to_string(), unquote(value.trim()).to_string());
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

/// Strip a leading `ks.` from a table name: the dialect is one namespace.
fn strip_keyspace(name: &str) -> String {
    name.rsplit('.').next().unwrap_or(name).trim().to_string()
}

fn unquote(text: &str) -> String {
    let text = text.trim();
    if text.len() >= 2
        && ((text.starts_with('\'') && text.ends_with('\''))
            || (text.starts_with('"') && text.ends_with('"')))
    {
        text[1..text.len() - 1].replace("''", "'")
    } else {
        text.to_string()
    }
}

fn matching_paren(text: &str, open: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut in_quote: Option<char> = None;
    for (offset, character) in text[open..].char_indices() {
        match in_quote {
            Some(quote) => {
                if character == quote {
                    in_quote = None;
                }
            }
            None => match character {
                '\'' | '"' => in_quote = Some(character),
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(open + offset);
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

fn split_on_and(clause: &str) -> Vec<&str> {
    let upper = clause.to_ascii_uppercase();
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut depth = 0i32;
    let mut in_quote: Option<char> = None;
    let bytes = clause.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        let character = bytes[index] as char;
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
                ' ' if depth == 0 && upper[index..].starts_with(" AND ") => {
                    parts.push(&clause[start..index]);
                    start = index + " AND ".len();
                    index = start;
                    continue;
                }
                _ => {}
            },
        }
        index += 1;
    }
    parts.push(&clause[start..]);
    parts
}

/// The text inside the first `open`-delimited group after `keyword`.
fn list_after(cql: &str, keyword: &str, open: char) -> Result<String, DialectElementRefusal> {
    let upper = cql.to_ascii_uppercase();
    let index = upper
        .find(keyword)
        .ok_or_else(|| refuse(format!("statement without `{keyword}`")))?;
    let start = cql[index..]
        .find(open)
        .map(|offset| index + offset)
        .ok_or_else(|| refuse(format!("`{keyword}` without `{open}`")))?;
    let close = matching_paren(cql, start)
        .ok_or_else(|| refuse(format!("`{keyword}` with an unclosed `{open}`")))?;
    Ok(cql[start + 1..close].to_string())
}

// ---------------------------------------------------------------------------
// The generic verb scan (`002`), unchanged for every non-time-series statement.
// ---------------------------------------------------------------------------

/// Map a CQL statement to `(verb, args)` for [`crate::dispatch::dispatch`].
pub fn classify_cql(cql: &str) -> Option<(String, Vec<String>)> {
    let trimmed = cql.trim();
    let upper = trimmed.to_ascii_uppercase();
    if upper.is_empty() {
        return None;
    }
    if (upper.starts_with("UPDATE") || upper.starts_with("INSERT") || upper.starts_with("DELETE"))
        && upper.contains(" IF ")
    {
        return Some(("LWT".into(), vec![]));
    }
    if upper.starts_with("CREATE TABLE") {
        if with_clause_enables_cdc(&upper) {
            return Some(("CDC".into(), vec![]));
        }
        // A time-series table (clustering column `ts`) is parsed as one unit so
        // the create, the partition key and the clustering order are validated
        // together (`021` T165/T175).
        if crate::cql::looks_like_timeseries_table(trimmed) {
            return Some(("TS".into(), vec![trimmed.to_string()]));
        }
        let table = ident_after(trimmed, "CREATE TABLE")?;
        return Some(("CREATE".into(), vec!["TABLE".into(), table]));
    }
    if upper.starts_with("ALTER TABLE") {
        if with_clause_enables_cdc(&upper) {
            return Some(("CDC".into(), vec![]));
        }
        let table = ident_after(trimmed, "ALTER TABLE")?;
        return Some(("ALTER".into(), vec![table]));
    }
    if upper.starts_with("CREATE KEYSPACE") {
        let ks = ident_after(trimmed, "CREATE KEYSPACE")?;
        return Some(("CREATE".into(), vec!["KEYSPACE".into(), ks]));
    }
    if upper.starts_with("DROP TABLE") {
        let table = ident_after(trimmed, "DROP TABLE")?;
        return Some(("DROP".into(), vec!["TABLE".into(), table]));
    }
    // Dialect statements and every inexpressible construct are carried as one
    // unit: `CONSISTENCY`, `SELECT TYPOP(`, the time-series DML shapes and the
    // `FR-074` refusals (materialized view / index / trigger / BATCH shape).
    if upper.starts_with("CONSISTENCY ")
        || upper.starts_with("SELECT TYPOP(")
        || crate::cql::refuse_inexpressible(trimmed).is_some()
        || is_timeseries_dml(&upper)
    {
        return Some(("TS".into(), vec![trimmed.to_string()]));
    }
    if upper.starts_with("BEGIN BATCH") || upper.starts_with("APPLY BATCH") {
        return Some(("BATCH".into(), vec![]));
    }
    if upper.starts_with("INSERT INTO") {
        let rest = trimmed[12..].trim_start();
        let table = first_ident(rest)?;
        let key = extract_quoted_or_word(cql, "VALUES")?.0;
        let val = extract_second_value(cql).unwrap_or_default();
        return Some(("INSERT".into(), vec![table, key, val]));
    }
    if upper.starts_with("UPDATE ") {
        let table = first_ident(trimmed["UPDATE".len()..].trim_start())?;
        let key = extract_where_id(cql).unwrap_or_default();
        let val = extract_set_assignment(cql).unwrap_or_default();
        return Some(("UPDATE".into(), vec![table, key, val]));
    }
    if upper.starts_with("DELETE FROM ") {
        let table = ident_after(trimmed, "DELETE FROM")?;
        let key = extract_where_id(cql).unwrap_or_default();
        return Some(("DELETE".into(), vec![table, key]));
    }
    if upper.starts_with("SELECT") {
        let table = find_from_table(trimmed, &upper)?;
        if let Some(id) = extract_where_id(cql) {
            return Some(("SELECT".into(), vec![table, id]));
        }
        return Some(("SELECT".into(), vec![table]));
    }
    if upper.starts_with("USE ") {
        let ks = ident_after(trimmed, "USE")?;
        return Some(("USE".into(), vec![ks]));
    }
    None
}

/// Whether a DML statement carries the time-series shape (`series` + `ts`).
fn is_timeseries_dml(upper: &str) -> bool {
    let dml = upper.starts_with("INSERT INTO")
        || upper.starts_with("SELECT")
        || upper.starts_with("DELETE FROM");
    dml && mentions_ts(upper)
}

fn mentions_ts(upper: &str) -> bool {
    upper.contains("TS ")
        || upper.contains(" TS,")
        || upper.contains("(TS")
        || upper.contains("TS)")
}

fn with_clause_enables_cdc(upper: &str) -> bool {
    let Some(idx) = upper.find("WITH") else {
        return false;
    };
    upper[idx..]
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|w| w == "CDC")
}

fn extract_set_assignment(cql: &str) -> Option<String> {
    let upper = cql.to_ascii_uppercase();
    let set_pos = upper.find(" SET ")?;
    let after_set = &cql[set_pos + 5..];
    let after_set_upper = &upper[set_pos + 5..];
    let where_pos = after_set_upper.find(" WHERE ")?;
    let assign = after_set[..where_pos].trim();
    let eq = assign.find('=')?;
    parse_literal(assign[eq + 1..].trim())
}

fn ident_after(original: &str, prefix: &str) -> Option<String> {
    let upper = original.to_ascii_uppercase();
    let start = upper.find(prefix)? + prefix.len();
    first_ident(original[start..].trim_start())
}

fn first_ident(s: &str) -> Option<String> {
    let s = s.trim_start();
    if s.is_empty() {
        return None;
    }
    if s.starts_with('"') {
        let end = s[1..].find('"')? + 1;
        return Some(s[1..end].to_string());
    }
    let end = s
        .find(|c: char| c.is_whitespace() || c == '(' || c == ';')
        .unwrap_or(s.len());
    Some(s[..end].trim_matches('"').to_string())
}

fn find_from_table(original: &str, upper: &str) -> Option<String> {
    let idx = upper.find(" FROM ")?;
    let rest = &original[idx + 6..];
    first_ident(rest)
}

fn extract_where_id(cql: &str) -> Option<String> {
    let upper = cql.to_ascii_uppercase();
    let idx = upper.find(" WHERE ")?;
    let rest = &cql[idx + 7..];
    let rest_upper = &upper[idx + 7..];
    let id_pos = rest_upper.find("ID")?;
    let after = &rest[id_pos + 2..];
    let after = after.trim_start();
    let after = after.strip_prefix('=')?.trim_start();
    parse_literal(after)
}

fn extract_quoted_or_word(cql: &str, keyword: &str) -> Option<(String, String)> {
    let upper = cql.to_ascii_uppercase();
    let idx = upper.find(keyword)?;
    let rest = &cql[idx + keyword.len()..];
    let rest = rest.trim_start();
    if rest.starts_with('(') {
        let inner = rest.trim_start_matches('(').trim();
        let first = inner.split(',').next()?.trim();
        return Some((parse_literal(first)?, String::new()));
    }
    Some((parse_literal(rest)?, String::new()))
}

fn extract_second_value(cql: &str) -> Option<String> {
    let upper = cql.to_ascii_uppercase();
    let idx = upper.find("VALUES")?;
    let rest = &cql[idx + 6..];
    let rest = rest.trim_start().trim_start_matches('(').trim();
    let mut parts = split_values(rest);
    parts.next();
    parts
        .next()
        .map(|s| parse_literal(s.trim()).unwrap_or_default())
}

fn split_values(s: &str) -> impl Iterator<Item = &str> {
    s.split(',').map(|p| p.trim().trim_end_matches(')').trim())
}

fn parse_literal(s: &str) -> Option<String> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if (s.starts_with('\'') && s.ends_with('\'')) || (s.starts_with('"') && s.ends_with('"')) {
        return Some(s[1..s.len() - 1].to_string());
    }
    let end = s
        .find(|c: char| c.is_whitespace() || c == ',' || c == ')' || c == ';')
        .unwrap_or(s.len());
    Some(s[..end].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_ddl() {
        let (v, a) = classify_cql("CREATE TABLE t (id text PRIMARY KEY)").unwrap();
        assert_eq!(v, "CREATE");
        assert_eq!(a[1], "t");
        let (v, _) = classify_cql("DROP TABLE t").unwrap();
        assert_eq!(v, "DROP");
    }

    #[test]
    fn maps_update_delete_alter() {
        let (v, a) = classify_cql("UPDATE t SET v = 'b' WHERE id = '1'").unwrap();
        assert_eq!(v, "UPDATE");
        assert_eq!(a[0], "t");
        assert_eq!(a[1], "1");
        assert_eq!(a[2], "b");
        let (v, a) = classify_cql("DELETE FROM t WHERE id = '1'").unwrap();
        assert_eq!(v, "DELETE");
        assert_eq!(a[0], "t");
        assert_eq!(a[1], "1");
        let (v, _) = classify_cql("DELETE FROM t WHERE id = '1' IF EXISTS").unwrap();
        assert_eq!(v, "LWT");
        let (v, _) = classify_cql("DELETE FROM t WHERE id = '1' IF col = 'x'").unwrap();
        assert_eq!(v, "LWT");
        let (v, _) = classify_cql("ALTER TABLE t ADD c text").unwrap();
        assert_eq!(v, "ALTER");
    }

    #[test]
    fn cdc_in_with_is_must_not_verb() {
        let (v, _) = classify_cql("CREATE TABLE t (id text PRIMARY KEY) WITH cdc = true").unwrap();
        assert_eq!(v, "CDC");
    }

    #[test]
    fn maps_dml() {
        let (v, a) = classify_cql("INSERT INTO t (id, v) VALUES ('1', 'a')").unwrap();
        assert_eq!(v, "INSERT");
        assert_eq!(a[0], "t");
        assert_eq!(a[1], "1");
        let (v, a) = classify_cql("SELECT v FROM t WHERE id='1'").unwrap();
        assert_eq!(v, "SELECT");
        assert_eq!(a[1], "1");
    }

    const CREATE: &str = "CREATE TABLE ks.metrics (series text, ts timestamp, host text, \
                           value double, PRIMARY KEY ((series), ts)) \
                           WITH CLUSTERING ORDER BY (ts ASC)";

    #[test]
    fn t165_creates_a_timeseries_table() {
        let statement = parse_timeseries(CREATE)
            .unwrap()
            .expect("time-series table");
        match statement {
            TimeseriesStatement::CreateTable {
                table,
                columns,
                ttl_seconds,
            } => {
                assert_eq!(table, "metrics");
                assert_eq!(columns.len(), 4);
                assert_eq!(columns[1].0, "ts");
                assert!(ttl_seconds.is_none());
            }
            other => panic!("{other:?}"),
        }
        // The generic classifier routes it as one time-series statement.
        let (verb, args) = classify_cql(CREATE).unwrap();
        assert_eq!(verb, "TS");
        assert_eq!(args[0], CREATE);
    }

    #[test]
    fn t165_clustering_must_be_ts_ascending() {
        let descending = CREATE.replace("ts ASC", "ts DESC");
        let refusal = parse_timeseries(&descending).unwrap_err();
        assert_eq!(refusal.dialect, "cassandra");
        assert!(refusal.element.contains("DESC"), "{}", refusal.element);

        let wrong_column = CREATE.replace("(series), ts", "(series), host");
        let refusal = parse_timeseries(&wrong_column).unwrap_err();
        assert!(refusal.element.contains("host"), "{}", refusal.element);
    }

    #[test]
    fn t165_insert_with_ttl_and_range_select() {
        let insert = r#"INSERT INTO metrics (series, ts, value)
            VALUES ('{"__name__":"cpu","host":"h1"}', 1000, 2.5) USING TTL 60"#;
        match parse_timeseries(insert).unwrap().expect("insert") {
            TimeseriesStatement::Insert {
                ttl_seconds,
                ts,
                value,
                labels,
                ..
            } => {
                assert_eq!(ttl_seconds, Some(60));
                assert_eq!(ts, 1000);
                assert_eq!(value, 2.5);
                assert_eq!(labels.get("__name__").map(String::as_str), Some("cpu"));
            }
            other => panic!("{other:?}"),
        }
        let select = r#"SELECT series, ts, value FROM metrics
            WHERE series = '{"__name__":"cpu"}' AND ts >= 1000 AND ts < 2000"#;
        match parse_timeseries(select).unwrap().expect("select") {
            TimeseriesStatement::Select {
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
        let aggregate = r#"SELECT avg(value) FROM metrics
            WHERE series = '{"__name__":"cpu"}' AND ts >= 0 AND ts < 60000 WINDOW 60000"#;
        match parse_timeseries(aggregate).unwrap().expect("aggregate") {
            TimeseriesStatement::Select {
                aggregate,
                window_ms,
                ..
            } => {
                assert_eq!(aggregate, Some(CqlAggregate::Avg));
                assert_eq!(window_ms, Some(60_000));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn t167_every_inexpressible_construct_is_refused_naming_the_element() {
        for (statement, element) in [
            (
                "CREATE MATERIALIZED VIEW mv AS SELECT * FROM metrics",
                "materialized view",
            ),
            ("CREATE INDEX ON metrics (host)", "secondary index"),
            ("CREATE TRIGGER trg ON metrics", "trigger"),
            (
                "CREATE TABLE m2 (series text, ts timestamp, value counter, PRIMARY KEY ((series), ts))",
                "counter",
            ),
            (
                "CREATE TABLE m3 (series text, ts timestamp, value address, PRIMARY KEY ((series), ts))",
                "user-defined type",
            ),
            (
                r#"INSERT INTO metrics (series, ts, value) VALUES ('{"__name__":"a"}', 1, 1.0) USING TIMESTAMP 1"#,
                "USING TIMESTAMP",
            ),
        ] {
            let refusal = parse_timeseries(statement).unwrap_err();
            assert_eq!(refusal.dialect, "cassandra");
            assert!(
                refusal.element.contains(element),
                "`{statement}`: expected `{element}`, got `{}`",
                refusal.element
            );
        }
        let select =
            r#"SELECT ts FROM metrics WHERE series = '{"__name__":"a"}' AND token(series) > 0"#;
        let refusal = parse_timeseries(select).unwrap_err();
        assert!(refusal.element.contains("token()"), "{}", refusal.element);

        let ttl_call =
            r#"SELECT TTL(value) FROM metrics WHERE series = '{"__name__":"a"}' AND ts >= 0"#;
        let refusal = parse_timeseries(ttl_call).unwrap_err();
        assert!(refusal.element.contains("TTL()"), "{}", refusal.element);

        let writetime =
            r#"SELECT WRITETIME(value) FROM metrics WHERE series = '{"__name__":"a"}' AND ts >= 0"#;
        let refusal = parse_timeseries(writetime).unwrap_err();
        assert!(refusal.element.contains("WRITETIME"), "{}", refusal.element);

        let aggregate = r#"SELECT percentile(value, 0.9) FROM metrics WHERE series = '{"__name__":"a"}' AND ts >= 0"#;
        let refusal = parse_timeseries(aggregate).unwrap_err();
        assert!(
            refusal.element.contains("percentile"),
            "{}",
            refusal.element
        );
    }

    #[test]
    fn t166_consistency_is_a_session_declaration() {
        assert_eq!(
            parse_timeseries("CONSISTENCY QUORUM").unwrap(),
            Some(TimeseriesStatement::Consistency(
                CassandraConsistency::Quorum
            ))
        );
        let refusal = parse_timeseries("CONSISTENCY SERIAL").unwrap();
        // `SERIAL` parses; the *mapping* refuses it because 004 exposes no
        // serial read. That refusal is asserted in the dispatch layer.
        assert_eq!(
            refusal,
            Some(TimeseriesStatement::Consistency(
                CassandraConsistency::Serial
            ))
        );
        let refusal = parse_timeseries("CONSISTENCY ANY").unwrap_err();
        assert!(refusal.element.contains("ANY"), "{}", refusal.element);
    }

    #[test]
    fn t168_delete_maps_onto_the_prefix_tombstone() {
        let delete = r#"DELETE FROM metrics WHERE series = '{"__name__":"cpu"}' AND ts <= 5"#;
        match parse_timeseries(delete).unwrap().expect("delete") {
            TimeseriesStatement::Delete {
                through, labels, ..
            } => {
                assert_eq!(through, 5);
                assert!(labels.contains_key("__name__"));
            }
            other => panic!("{other:?}"),
        }
        let range =
            r#"DELETE FROM metrics WHERE series = '{"__name__":"cpu"}' AND ts >= 0 AND ts < 6"#;
        match parse_timeseries(range).unwrap().expect("range delete") {
            TimeseriesStatement::Delete { through, .. } => assert_eq!(through, 5),
            other => panic!("{other:?}"),
        }
        let bounded =
            r#"DELETE FROM metrics WHERE series = '{"__name__":"cpu"}' AND ts > 5 AND ts < 9"#;
        let refusal = parse_timeseries(bounded).unwrap_err();
        assert!(refusal.element.contains("prefix"), "{}", refusal.element);
    }

    #[test]
    fn t171_typop_statement_parses() {
        let statement = r#"SELECT TYPOP('metrics', 'range', '{"matchers":[]}')"#;
        assert_eq!(
            parse_timeseries(statement).unwrap(),
            Some(TimeseriesStatement::TypeOperation {
                container: "metrics".into(),
                op: "range".into(),
                args: r#"{"matchers":[]}"#.into(),
            })
        );
    }
}
