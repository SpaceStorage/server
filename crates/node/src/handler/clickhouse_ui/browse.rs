//! Data browser, insert and export (`FR-CH-225`/`FR-CH-226`).
//!
//! Every read is one bounded `SELECT` composed from the table's real columns
//! (read from `system.columns`) and executed through the handler, so paging,
//! filtering and sorting go through the same planner, authorization and
//! admission controller a client statement does. Insert and export do the same:
//! the insert is an ordinary `INSERT … VALUES` and the export encodes the
//! engine's own result in a format the engine supports.

use serde_json::Value;

use spacestorage_columnar::format::{FormatConfig, FormatKind, encode_to_vec};
use spacestorage_handler_clickhouse::ClickHouseReply;
use spacestorage_query::CancelToken;

use super::{
    BrowseFilter, BrowsePage, BrowseRequest, BrowseSort, CH_UI_DEFAULT_EXPORT_ROWS,
    CH_UI_DEFAULT_PAGE_ROWS, CH_UI_MAX_EXPORT_ROWS, CH_UI_MAX_INSERT_ROWS, CH_UI_MAX_PAGE_ROWS,
    ChUiColumn, ChUiError, ChUiScope, ChUiService, ExportBody, ExportRequest, InsertOutcome,
    InsertRequest, elapsed_ms, now_marker, quote_ident, quote_string,
};
use spacestorage_admin_ui::UiPrincipal;

/// A table's columns as the engine reports them.
async fn real_columns(
    service: &ChUiService,
    session: &mut spacestorage_handler_clickhouse::SessionState,
    database: &str,
    table: &str,
) -> Result<Vec<ChUiColumn>, ChUiError> {
    let rows = service
        .rows(
            session,
            &format!(
                "SELECT name, type FROM system.columns \
                 WHERE database = {} AND table = {} ORDER BY position",
                quote_string(database),
                quote_string(table)
            ),
        )
        .await?;
    if rows.rows.is_empty() {
        return Err(ChUiError::UnknownObject(format!(
            "table {database}.{table} has no columns in this tenant"
        )));
    }
    Ok(rows
        .rows
        .iter()
        .map(|row| ChUiColumn {
            name: row
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            type_name: row
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        })
        .collect())
}

fn split_names(request: (String, String)) -> Result<(String, String), ChUiError> {
    let database = request.0.trim().to_string();
    let table = request.1.trim().to_string();
    if database.is_empty() || table.is_empty() {
        return Err(ChUiError::Invalid(
            "a database and a table name are required".into(),
        ));
    }
    Ok((database, table))
}

fn select_list(requested: &[String], real: &[ChUiColumn]) -> Result<String, ChUiError> {
    if requested.is_empty() {
        return Ok("*".to_string());
    }
    let mut parts = Vec::with_capacity(requested.len());
    for name in requested {
        let name = name.trim();
        if !real.iter().any(|column| column.name == name) {
            return Err(ChUiError::Invalid(format!(
                "column {name} does not exist on this table"
            )));
        }
        parts.push(quote_ident(name));
    }
    Ok(parts.join(", "))
}

fn literal(value: &Value) -> Result<String, ChUiError> {
    match value {
        Value::String(text) => Ok(quote_string(text)),
        Value::Bool(flag) => Ok(if *flag { "1".into() } else { "0".into() }),
        Value::Null => Ok("NULL".into()),
        Value::Number(number) => Ok(number.to_string()),
        other => Err(ChUiError::Invalid(format!(
            "a value of type {} cannot be a column literal",
            match other {
                Value::Array(_) => "array",
                Value::Object(_) => "object",
                _ => "unknown",
            }
        ))),
    }
}

fn where_clause(filters: &[BrowseFilter], real: &[ChUiColumn]) -> Result<String, ChUiError> {
    if filters.is_empty() {
        return Ok(String::new());
    }
    let mut parts = Vec::with_capacity(filters.len());
    for filter in filters {
        let column = filter.column.trim();
        if !real.iter().any(|known| known.name == column) {
            return Err(ChUiError::Invalid(format!(
                "filter names unknown column {column}"
            )));
        }
        let operator = match filter.op.trim().to_ascii_lowercase().as_str() {
            "eq" => "=",
            "ne" => "!=",
            "gt" => ">",
            "gte" => ">=",
            "lt" => "<",
            "lte" => "<=",
            "like" => "LIKE",
            other => {
                return Err(ChUiError::Invalid(format!(
                    "filter operator {other} is not one of eq, ne, gt, gte, lt, lte, like"
                )));
            }
        };
        parts.push(format!(
            "{} {operator} {}",
            quote_ident(column),
            literal(&filter.value)?
        ));
    }
    Ok(format!(" WHERE {}", parts.join(" AND ")))
}

fn order_clause(sort: Option<&BrowseSort>, real: &[ChUiColumn]) -> Result<String, ChUiError> {
    let Some(sort) = sort else {
        return Ok(String::new());
    };
    let column = sort.column.trim();
    if !real.iter().any(|known| known.name == column) {
        return Err(ChUiError::Invalid(format!(
            "sort names unknown column {column}"
        )));
    }
    let direction = match sort.direction.trim().to_ascii_lowercase().as_str() {
        "asc" => "ASC",
        "desc" => "DESC",
        other => {
            return Err(ChUiError::Invalid(format!(
                "sort direction {other} is not asc or desc"
            )));
        }
    };
    Ok(format!(" ORDER BY {} {direction}", quote_ident(column)))
}

fn select_sql(
    database: &str,
    table: &str,
    request_columns: &[String],
    filters: &[BrowseFilter],
    sort: Option<&BrowseSort>,
    real: &[ChUiColumn],
    limit: u64,
    offset: Option<u64>,
) -> Result<String, ChUiError> {
    let columns = select_list(request_columns, real)?;
    let mut sql = format!(
        "SELECT {columns} FROM {}.{}",
        quote_ident(database),
        quote_ident(table)
    );
    sql.push_str(&where_clause(filters, real)?);
    sql.push_str(&order_clause(sort, real)?);
    sql.push_str(&format!(" LIMIT {limit}"));
    if let Some(offset) = offset {
        sql.push_str(&format!(" OFFSET {offset}"));
    }
    Ok(sql)
}

/// One bounded page through real SQL.
pub(crate) async fn browse(
    service: &ChUiService,
    principal: &UiPrincipal,
    request: &BrowseRequest,
) -> Result<BrowsePage, ChUiError> {
    let (database, table) = split_names((request.database.clone(), request.table.clone()))?;
    let page_size = request.page_size.unwrap_or(CH_UI_DEFAULT_PAGE_ROWS as u64);
    if page_size == 0 || page_size > CH_UI_MAX_PAGE_ROWS as u64 {
        return Err(ChUiError::Bound {
            what: "browse page rows",
            requested: page_size,
            max: CH_UI_MAX_PAGE_ROWS as u64,
        });
    }
    let page_offset = request.page_offset.unwrap_or(0);
    let scope = ChUiScope {
        database: Some(database.clone()),
    };
    let mut session = service.session(principal, &scope)?;
    let real = real_columns(service, &mut session, &database, &table).await?;
    let sql = select_sql(
        &database,
        &table,
        &request.columns,
        &request.filters,
        request.sort.as_ref(),
        &real,
        page_size,
        Some(page_offset),
    )?;
    let rows = service.rows(&mut session, &sql).await?;
    let rows_count = rows.rows.len() as u64;
    Ok(BrowsePage {
        database,
        table,
        columns: rows.columns,
        rows_count,
        rows: rows.rows,
        page_size,
        page_offset,
        sql,
    })
}

/// Insert rows through the browser's insert form.
pub(crate) async fn insert(
    service: &ChUiService,
    principal: &UiPrincipal,
    request: &InsertRequest,
) -> Result<InsertOutcome, ChUiError> {
    let (database, table) = split_names((request.database.clone(), request.table.clone()))?;
    if request.columns.is_empty() {
        return Err(ChUiError::Invalid(
            "an insert needs at least one column".into(),
        ));
    }
    if request.values.is_empty() {
        return Err(ChUiError::Invalid(
            "an insert needs at least one row".into(),
        ));
    }
    if request.values.len() > CH_UI_MAX_INSERT_ROWS {
        return Err(ChUiError::Bound {
            what: "insert rows",
            requested: request.values.len() as u64,
            max: CH_UI_MAX_INSERT_ROWS as u64,
        });
    }
    let scope = ChUiScope {
        database: Some(database.clone()),
    };
    let mut session = service.session(principal, &scope)?;
    let real = real_columns(service, &mut session, &database, &table).await?;
    let mut quoted = Vec::with_capacity(request.columns.len());
    for name in &request.columns {
        let name = name.trim();
        if !real.iter().any(|column| column.name == name) {
            return Err(ChUiError::Invalid(format!(
                "insert names unknown column {name}"
            )));
        }
        quoted.push(quote_ident(name));
    }
    let mut rows = Vec::with_capacity(request.values.len());
    for row in &request.values {
        if row.len() != request.columns.len() {
            return Err(ChUiError::Invalid(format!(
                "insert row has {} values for {} columns",
                row.len(),
                request.columns.len()
            )));
        }
        let mut values = Vec::with_capacity(row.len());
        for value in row {
            values.push(literal(value)?);
        }
        rows.push(format!("({})", values.join(", ")));
    }
    let sql = format!(
        "INSERT INTO {}.{} ({}) VALUES {}",
        quote_ident(&database),
        quote_ident(&table),
        quoted.join(", "),
        rows.join(", ")
    );
    let started = now_marker();
    match spacestorage_handler_clickhouse::execute_sql_async(&mut session, &sql).await {
        ClickHouseReply::Ok => Ok(InsertOutcome {
            database,
            table,
            inserted_rows: request.values.len() as u64,
            sql,
            elapsed_ms: elapsed_ms(started),
        }),
        other => Err(service.decode(other).err().unwrap_or_else(|| {
            ChUiError::Invalid("the engine accepted the insert with no result".into())
        })),
    }
}

/// `csv` / `tsv` / `jsonl` are the formats this build renders; any other name is
/// refused by name with the supported list.
fn export_format(name: &str) -> Result<(FormatKind, &'static str, &'static str), ChUiError> {
    match name.trim().to_ascii_lowercase().as_str() {
        "csv" => Ok((FormatKind::Csv, "text/csv; charset=utf-8", "csv")),
        "tsv" | "tabseparated" => Ok((
            FormatKind::Tsv,
            "text/tab-separated-values; charset=utf-8",
            "tsv",
        )),
        "jsonl" | "jsoneachrow" | "json" => {
            Ok((FormatKind::JsonEachRow, "application/x-ndjson", "jsonl"))
        }
        other => Err(ChUiError::Invalid(format!(
            "export format {other} is not supported; use csv, tsv or jsonl"
        ))),
    }
}

/// Render a bounded `SELECT` in a supported format.
pub(crate) async fn export(
    service: &ChUiService,
    principal: &UiPrincipal,
    request: &ExportRequest,
) -> Result<ExportBody, ChUiError> {
    let (database, table) = split_names((request.database.clone(), request.table.clone()))?;
    let (kind, content_type, extension) = export_format(&request.format)?;
    let limit = request.limit.unwrap_or(CH_UI_DEFAULT_EXPORT_ROWS);
    if limit == 0 || limit > CH_UI_MAX_EXPORT_ROWS {
        return Err(ChUiError::Bound {
            what: "export rows",
            requested: limit,
            max: CH_UI_MAX_EXPORT_ROWS,
        });
    }
    let scope = ChUiScope {
        database: Some(database.clone()),
    };
    let mut session = service.session(principal, &scope)?;
    let real = real_columns(service, &mut session, &database, &table).await?;
    let sql = select_sql(
        &database,
        &table,
        &request.columns,
        &request.filters,
        request.sort.as_ref(),
        &real,
        limit,
        None,
    )?;
    let reply = spacestorage_handler_clickhouse::execute_sql_async(&mut session, &sql).await;
    let result = match reply {
        ClickHouseReply::Columnar { result, .. } => result,
        other => {
            return Err(service.decode(other).err().unwrap_or_else(|| {
                ChUiError::Invalid("the engine returned no rows for the export".into())
            }));
        }
    };
    let rows = result.rows;
    let bytes = encode_to_vec(&result, kind, &FormatConfig::default(), &CancelToken::new())
        .map_err(|error| ChUiError::Engine {
            code: u32::from(error.code()),
            name: "CANNOT_PARSE_INPUT_ASSERTION_FAILED".into(),
            message: error.to_string(),
        })?;
    Ok(ExportBody {
        content_type: content_type.to_string(),
        filename: format!("{database}.{table}.{extension}"),
        bytes,
        rows,
    })
}
