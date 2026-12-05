//! Name resolution and type checking (`contracts/chsql-ast.md` §5).
//!
//! `bind` never reads storage: the caller resolves the table through
//! `ColumnarCatalog` and passes its `ColumnarTableInfo`. The output is pure data
//! that `lower` turns into the one relational IR.

use std::collections::{BTreeMap, BTreeSet};

use spacestorage_types::ValueDomain;

use crate::ast::*;
use crate::refusal::{BAD_ARGUMENTS, ClickHouseError, NOT_IMPLEMENTED, TYPE_MISMATCH};
use spacestorage_query::columnar_ir::{
    ColumnDef, ColumnarTableInfo, PartitionSpec, TableSource,
};
use spacestorage_query::relational::LiteralValue;

#[derive(Debug, Clone, PartialEq)]
pub struct BoundStatement {
    pub kind: BoundKind,
    pub table: ColumnarTableInfo,
    pub referenced_columns: Vec<u16>,
    pub format: Option<Format>,
    pub namespace: String,
    pub database: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BoundKind {
    CreateTable {
        info: ColumnarTableInfo,
        if_not_exists: bool,
    },
    DropTable { database: String, table: String, if_exists: bool },
    Insert {
        columns: Vec<u16>,
        values: Option<Vec<Vec<BoundExpr>>>,
        select: Option<Box<BoundSelect>>,
    },
    Select(BoundSelect),
    Explain(Box<BoundStatement>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct BoundSelect {
    pub projection: Vec<BoundProjection>,
    /// `SELECT *`: the scan reads every column, represented by an empty
    /// projection (which means "all ordinals" in the IR).
    pub wildcard: bool,
    pub filter: Option<BoundExpr>,
    pub order: Vec<BoundOrder>,
    pub limit: Option<u64>,
    pub offset: u64,
    pub settings: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BoundProjection {
    pub ordinal: u16,
    pub alias: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BoundOrder {
    pub ordinal: u16,
    pub descending: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BoundExpr {
    Column(u16),
    Literal(LiteralValue),
    Unary {
        op: UnaryOp,
        expr: Box<BoundExpr>,
    },
    Binary {
        op: BinaryOp,
        left: Box<BoundExpr>,
        right: Box<BoundExpr>,
    },
    Between {
        expr: Box<BoundExpr>,
        low: Box<BoundExpr>,
        high: Box<BoundExpr>,
        negated: bool,
    },
    InList {
        expr: Box<BoundExpr>,
        list: Vec<BoundExpr>,
        negated: bool,
    },
}

pub fn bind(
    statement: &Statement<StatementKind>,
    descriptor: &ColumnarTableInfo,
    namespace: &str,
    database: &str,
) -> Result<BoundStatement, ClickHouseError> {
    match &statement.node {
        StatementKind::CreateTable(create) => bind_create(create, descriptor, namespace, database),
        StatementKind::DropTable(drop) => bind_drop(drop, descriptor, namespace, database),
        StatementKind::Insert(insert) => bind_insert(insert, descriptor, namespace, database),
        StatementKind::Select(select) => bind_select(select, descriptor, namespace, database),
        StatementKind::Explain(inner) => {
            let bound = bind(inner, descriptor, namespace, database)?;
            Ok(BoundStatement {
                kind: BoundKind::Explain(Box::new(bound.clone())),
                table: bound.table,
                referenced_columns: bound.referenced_columns,
                format: bound.format,
                namespace: namespace.to_string(),
                database: database.to_string(),
            })
        }
    }
}

fn bind_create(
    create: &CreateTable,
    descriptor: &ColumnarTableInfo,
    namespace: &str,
    database: &str,
) -> Result<BoundStatement, ClickHouseError> {
    check_table_name(&create.name, descriptor)?;
    let database = create
        .name
        .database()
        .unwrap_or(database)
        .to_string();
    let table = create.name.table().to_string();

    let mut seen = BTreeSet::new();
    let mut columns = Vec::new();
    for (ordinal, column) in create.columns.iter().enumerate() {
        if !seen.insert(column.name.name.clone()) {
            return Err(ClickHouseError::bad_arguments(
                format!("duplicate column {}", column.name.name),
                column.name.span,
            ));
        }
        let domain = domain_for_type(column.ty);
        if matches!(domain, ValueDomain::FixedString { len } if len == 0) {
            return Err(ClickHouseError::bad_arguments(
                "FixedString length must be at least 1",
                column.span,
            ));
        }
        let ordinal = u16::try_from(ordinal).map_err(|_| {
            ClickHouseError::bad_arguments("too many columns", column.span)
        })?;
        columns.push(ColumnDef {
            name: column.name.name.clone(),
            ordinal,
            domain,
            nullable: false,
            default: column.default.as_ref().map(|literal| literal_text(literal)),
            comment: column.comment.clone(),
        });
    }
    if columns.is_empty() {
        return Err(ClickHouseError::syntax(
            "a table needs at least one column",
            create.span,
        ));
    }

    let table_info = descriptor_table(&columns);

    if create.order_by.is_empty() {
        return Err(ClickHouseError::syntax(
            "ORDER BY must name at least one column",
            create.span,
        ));
    }
    for key in &create.order_by {
        let column = find_column(&table_info, &key.name)
            .ok_or_else(|| ClickHouseError::unknown_identifier(&key.name, key.span))?;
        if column.domain == ValueDomain::Float64 {
            return Err(ClickHouseError::bad_arguments(
                format!("Float64 column {} cannot be an ORDER BY key", key.name),
                key.span,
            ));
        }
    }
    if let Some(primary_key) = &create.primary_key {
        for key in primary_key {
            let column = find_column(&table_info, &key.name)
                .ok_or_else(|| ClickHouseError::unknown_identifier(&key.name, key.span))?;
            if column.domain == ValueDomain::Float64 {
                return Err(ClickHouseError::bad_arguments(
                    format!("Float64 column {} cannot be a PRIMARY KEY", key.name),
                    key.span,
                ));
            }
        }
        let prefix: Vec<&str> = create
            .order_by
            .iter()
            .take(primary_key.len())
            .map(|key| key.name.as_str())
            .collect();
        let wanted: Vec<&str> = primary_key.iter().map(|key| key.name.as_str()).collect();
        if prefix != wanted {
            return Err(ClickHouseError::bad_arguments(
                "PRIMARY KEY must be a prefix of ORDER BY",
                create.span,
            ));
        }
    }

    let partition_by = match &create.partition_by {
        None => PartitionSpec::None,
        Some(PartitionExpr::ToYYYYMM(column)) => {
            require_date_column(&table_info, column)?;
            PartitionSpec::ToYYYYMM {
                column: column.name.clone(),
            }
        }
        Some(PartitionExpr::ToYYYYMMDD(column)) => {
            require_date_column(&table_info, column)?;
            PartitionSpec::ToYYYYMMDD {
                column: column.name.clone(),
            }
        }
        Some(PartitionExpr::Column(column)) => {
            require_date_column(&table_info, column)?;
            PartitionSpec::Column {
                column: column.name.clone(),
            }
        }
    };

    let (index_granularity, settings) = validate_settings(&create.settings, true)?;

    let info = ColumnarTableInfo {
        table_id: uuid::Uuid::nil(),
        namespace: namespace.to_string(),
        database: database.clone(),
        name: table.clone(),
        engine: "MergeTree".into(),
        columns,
        order_by: create.order_by.iter().map(|key| key.name.clone()).collect(),
        primary_key: create
            .primary_key
            .as_ref()
            .map(|keys| keys.iter().map(|key| key.name.clone()).collect())
            .unwrap_or_default(),
        partition_by,
        schema_version: 1,
        index_granularity,
        settings,
        create_query: String::new(),
        source: TableSource::User {
            database: database.clone(),
            table: table.clone(),
        },
    };
    let referenced = info.columns.iter().map(|column| column.ordinal).collect();
    Ok(BoundStatement {
        kind: BoundKind::CreateTable {
            info: info.clone(),
            if_not_exists: create.if_not_exists,
        },
        table: info,
        referenced_columns: referenced,
        format: None,
        namespace: namespace.to_string(),
        database,
    })
}

fn bind_drop(
    drop: &DropTable,
    descriptor: &ColumnarTableInfo,
    namespace: &str,
    database: &str,
) -> Result<BoundStatement, ClickHouseError> {
    check_table_name(&drop.name, descriptor)?;
    let database = drop.name.database().unwrap_or(database).to_string();
    let table = drop.name.table().to_string();
    Ok(BoundStatement {
        kind: BoundKind::DropTable {
            database: database.clone(),
            table,
            if_exists: drop.if_exists,
        },
        table: descriptor.clone(),
        referenced_columns: Vec::new(),
        format: None,
        namespace: namespace.to_string(),
        database: drop.name.database().unwrap_or(&database).to_string(),
    })
}

fn bind_insert(
    insert: &Insert,
    descriptor: &ColumnarTableInfo,
    namespace: &str,
    database: &str,
) -> Result<BoundStatement, ClickHouseError> {
    check_table_name(&insert.table, descriptor)?;

    let columns: Vec<&ColumnDef> = match &insert.columns {
        Some(names) => {
            let mut seen = BTreeSet::new();
            let mut columns = Vec::new();
            for name in names {
                if !seen.insert(name.name.clone()) {
                    return Err(ClickHouseError::bad_arguments(
                        format!("column {} is specified twice", name.name),
                        name.span,
                    ));
                }
                columns.push(
                    find_column(descriptor, &name.name)
                        .ok_or_else(|| ClickHouseError::unknown_identifier(&name.name, name.span))?,
                );
            }
            // Every omitted column must have a DEFAULT.
            for column in &descriptor.columns {
                if !seen.contains(&column.name) && column.default.is_none() {
                    return Err(ClickHouseError::bad_arguments(
                        format!("column {} has no DEFAULT", column.name),
                        insert.span,
                    ));
                }
            }
            columns
        }
        None => descriptor.columns.iter().collect(),
    };

    let ordinals: Vec<u16> = columns.iter().map(|column| column.ordinal).collect();
    let (values, select, referenced): (
        Option<Vec<Vec<BoundExpr>>>,
        Option<Box<BoundSelect>>,
        Vec<u16>,
    ) = match &insert.source {
        InsertSource::Values(rows) => {
            let mut bound_rows = Vec::new();
            let mut referenced = BTreeSet::new();
            for row in rows {
                if row.len() != columns.len() {
                    return Err(ClickHouseError::syntax(
                        format!(
                            "VALUES row has {} values but {} columns were named",
                            row.len(),
                            columns.len()
                        ),
                        insert.span,
                    ));
                }
                let mut bound_row = Vec::new();
                for (expr, column) in row.iter().zip(&columns) {
                    let bound = bind_expr(expr, descriptor)?;
                    let bound = coerce(bound, column.domain, expr.span())?;
                    collect_columns(&bound, &mut referenced);
                    bound_row.push(bound);
                }
                bound_rows.push(bound_row);
            }
            (Some(bound_rows), None, referenced.into_iter().collect())
        }
        InsertSource::Select(select) => {
            let bound = bind_select(select, descriptor, namespace, database)?;
            let select = match bound.kind {
                BoundKind::Select(select) => select,
                _ => {
                    return Err(ClickHouseError::syntax(
                        "INSERT SELECT did not bind to a SELECT",
                        select.span,
                    ));
                }
            };
            if select.projection.len() != columns.len() {
                return Err(ClickHouseError::syntax(
                    format!(
                        "INSERT SELECT returns {} columns but {} were named",
                        select.projection.len(),
                        columns.len()
                    ),
                    insert.span,
                ));
            }
            let referenced = select.referenced_columns(descriptor);
            (None, Some(Box::new(select)), referenced)
        }
    };

    let referenced: Vec<u16> = referenced.into_iter().collect();
    Ok(BoundStatement {
        kind: BoundKind::Insert {
            columns: ordinals,
            values,
            select,
        },
        table: descriptor.clone(),
        referenced_columns: referenced,
        format: None,
        namespace: namespace.to_string(),
        database: insert.table.database().unwrap_or(database).to_string(),
    })
}

fn bind_select(
    select: &Select,
    descriptor: &ColumnarTableInfo,
    namespace: &str,
    database: &str,
) -> Result<BoundStatement, ClickHouseError> {
    check_table_name(&select.from, descriptor)?;

    let mut projection = Vec::new();
    let mut wildcard = false;
    for item in &select.projection {
        match item {
            SelectItem::Wildcard => {
                wildcard = true;
                for column in &descriptor.columns {
                    projection.push(BoundProjection {
                        ordinal: column.ordinal,
                        alias: None,
                    });
                }
            }
            SelectItem::Column { name, alias } => {
                let column = find_column(descriptor, &name.name)
                    .ok_or_else(|| ClickHouseError::unknown_identifier(&name.name, name.span))?;
                projection.push(BoundProjection {
                    ordinal: column.ordinal,
                    alias: alias.as_ref().map(|alias| alias.name.clone()),
                });
            }
        }
    }

    let filter = match &select.filter {
        Some(expr) => Some(bind_expr(expr, descriptor)?),
        None => None,
    };

    if select.offset.is_some() && select.limit.is_none() {
        return Err(ClickHouseError::bad_arguments(
            "OFFSET requires LIMIT",
            select.span,
        ));
    }

    let mut order = Vec::new();
    for item in &select.order_by {
        let ordinal = projection
            .iter()
            .find(|projected| {
                descriptor.columns.iter().any(|column| {
                    column.ordinal == projected.ordinal
                        && projected
                            .alias
                            .as_deref()
                            .is_some_and(|alias| alias == item.column.name)
                })
            })
            .map(|projected| projected.ordinal)
            .or_else(|| {
                find_column(descriptor, &item.column.name).map(|column| column.ordinal)
            })
            .ok_or_else(|| {
                ClickHouseError::unknown_identifier(&item.column.name, item.column.span)
            })?;
        order.push(BoundOrder {
            ordinal,
            descending: item.direction == Direction::Desc,
        });
    }

    let (_, settings) = validate_settings(&select.settings, false)?;

    let bound = BoundSelect {
        projection,
        wildcard,
        filter,
        order,
        limit: select.limit,
        offset: select.offset.unwrap_or(0),
        settings,
    };
    let referenced = bound.referenced_columns(descriptor);
    let format = select.format;
    Ok(BoundStatement {
        kind: BoundKind::Select(bound),
        table: descriptor.clone(),
        referenced_columns: referenced,
        format,
        namespace: namespace.to_string(),
        database: select.from.database().unwrap_or(database).to_string(),
    })
}

impl BoundSelect {
    fn referenced_columns(&self, _descriptor: &ColumnarTableInfo) -> Vec<u16> {
        let mut set = BTreeSet::new();
        for projected in &self.projection {
            set.insert(projected.ordinal);
        }
        if let Some(filter) = &self.filter {
            collect_columns(filter, &mut set);
        }
        for order in &self.order {
            set.insert(order.ordinal);
        }
        set.into_iter().collect()
    }
}

fn bind_expr(expr: &Expr, descriptor: &ColumnarTableInfo) -> Result<BoundExpr, ClickHouseError> {
    match expr {
        Expr::Literal(literal, span) => Ok(BoundExpr::Literal(default_literal(literal, *span)?)),
        Expr::Column(name) => {
            let column = find_column(descriptor, name.table())
                .ok_or_else(|| ClickHouseError::unknown_identifier(name.table(), name.span))?;
            Ok(BoundExpr::Column(column.ordinal))
        }
        Expr::Unary { op, expr, .. } => Ok(BoundExpr::Unary {
            op: *op,
            expr: Box::new(bind_expr(expr, descriptor)?),
        }),
        Expr::Binary { op, left, right, span } => {
            let left = bind_expr(left, descriptor)?;
            let right = bind_expr(right, descriptor)?;
            let (left, right) = coerce_binary(*op, left, right, descriptor, *span)?;
            Ok(BoundExpr::Binary {
                op: *op,
                left: Box::new(left),
                right: Box::new(right),
            })
        }
        Expr::Between {
            expr,
            low,
            high,
            negated,
            span,
        } => {
            let subject = bind_expr(expr, descriptor)?;
            let mut low = bind_expr(low, descriptor)?;
            let mut high = bind_expr(high, descriptor)?;
            if let Some(domain) = expr_domain(&subject, descriptor) {
                low = coerce(low, domain, *span)?;
                high = coerce(high, domain, *span)?;
            }
            Ok(BoundExpr::Between {
                expr: Box::new(subject),
                low: Box::new(low),
                high: Box::new(high),
                negated: *negated,
            })
        }
        Expr::InList {
            expr,
            list,
            negated,
            span,
        } => {
            let subject = bind_expr(expr, descriptor)?;
            let domain = expr_domain(&subject, descriptor);
            let mut bound_list = Vec::new();
            for item in list {
                let mut bound = bind_expr(item, descriptor)?;
                if let Some(domain) = domain {
                    bound = coerce(bound, domain, *span)?;
                }
                bound_list.push(bound);
            }
            Ok(BoundExpr::InList {
                expr: Box::new(subject),
                list: bound_list,
                negated: *negated,
            })
        }
    }
}

fn coerce_binary(
    op: BinaryOp,
    left: BoundExpr,
    right: BoundExpr,
    descriptor: &ColumnarTableInfo,
    span: Span,
) -> Result<(BoundExpr, BoundExpr), ClickHouseError> {
    let left_domain = expr_domain(&left, descriptor);
    let right_domain = expr_domain(&right, descriptor);

    if op == BinaryOp::Div {
        if let BoundExpr::Literal(LiteralValue::Int(0) | LiteralValue::UInt(0)) = right {
            return Err(ClickHouseError::bad_arguments("division by zero", span));
        }
    }

    if op.is_comparison() {
        // A literal adopts the other side's domain even when its own domain is
        // not directly comparable: a string against a Date column is a date
        // literal, not a type error.
        if matches!(right, BoundExpr::Literal(_)) {
            if let Some(domain) = left_domain {
                let right = coerce(right, domain, span)?;
                return Ok((left, right));
            }
        }
        if matches!(left, BoundExpr::Literal(_)) {
            if let Some(domain) = right_domain {
                let left = coerce(left, domain, span)?;
                return Ok((left, right));
            }
        }
        match (left_domain, right_domain) {
            (Some(domain), Some(other)) => {
                if !comparable(domain, other) {
                    return Err(ClickHouseError::type_mismatch(
                        domain.report_name(),
                        other.report_name(),
                        span,
                    ));
                }
                if matches!(right, BoundExpr::Literal(_)) && expr_domain(&left, descriptor).is_some()
                {
                    let right = coerce(right, domain, span)?;
                    return Ok((left, right));
                }
                if matches!(left, BoundExpr::Literal(_)) && expr_domain(&right, descriptor).is_some()
                {
                    let left = coerce(left, other, span)?;
                    return Ok((left, right));
                }
            }
            (Some(domain), None) => {
                return Ok((left, resolve_untyped(right, domain, descriptor, span)?));
            }
            (None, Some(domain)) => {
                return Ok((resolve_untyped(left, domain, descriptor, span)?, right));
            }
            (None, None) => {}
        }
    }
    Ok((left, right))
}

fn resolve_untyped(
    expr: BoundExpr,
    domain: ValueDomain,
    descriptor: &ColumnarTableInfo,
    span: Span,
) -> Result<BoundExpr, ClickHouseError> {
    if let Some(other) = expr_domain(&expr, descriptor) {
        if !comparable(domain, other) {
            return Err(ClickHouseError::type_mismatch(
                domain.report_name(),
                other.report_name(),
                span,
            ));
        }
        return Ok(expr);
    }
    coerce(expr, domain, span)
}

fn expr_domain(expr: &BoundExpr, descriptor: &ColumnarTableInfo) -> Option<ValueDomain> {
    match expr {
        BoundExpr::Column(ordinal) => descriptor
            .columns
            .iter()
            .find(|column| column.ordinal == *ordinal)
            .map(|column| column.domain),
        BoundExpr::Literal(value) => Some(literal_domain(value)),
        BoundExpr::Unary { op: UnaryOp::Neg, expr } => expr_domain(expr, descriptor),
        BoundExpr::Unary { .. } => None,
        BoundExpr::Binary { op, left, right } => {
            if op.is_comparison() || matches!(op, BinaryOp::And | BinaryOp::Or) {
                None
            } else {
                match (expr_domain(left, descriptor), expr_domain(right, descriptor)) {
                    (Some(left), Some(right)) => Some(wider(left, right)),
                    (Some(domain), None) | (None, Some(domain)) => Some(domain),
                    (None, None) => None,
                }
            }
        }
        BoundExpr::Between { .. } | BoundExpr::InList { .. } => None,
    }
}

fn literal_domain(value: &LiteralValue) -> ValueDomain {
    match value {
        LiteralValue::UInt(_) => ValueDomain::Uint64,
        LiteralValue::Int(_) => ValueDomain::Int64,
        LiteralValue::Float(_) => ValueDomain::Float64,
        LiteralValue::String(_) => ValueDomain::Utf8,
        LiteralValue::FixedString(_) => ValueDomain::Bytes,
        LiteralValue::Date(_) => ValueDomain::Date,
        LiteralValue::DateTime(_) => ValueDomain::DateTime,
    }
}

fn wider(left: ValueDomain, right: ValueDomain) -> ValueDomain {
    if is_float(left) || is_float(right) {
        ValueDomain::Float64
    } else if is_unsigned(left) && is_unsigned(right) {
        ValueDomain::Uint64
    } else {
        ValueDomain::Int64
    }
}

fn is_float(domain: ValueDomain) -> bool {
    matches!(domain, ValueDomain::Float32 | ValueDomain::Float64)
}

fn is_integer(domain: ValueDomain) -> bool {
    matches!(
        domain,
        ValueDomain::Int8
            | ValueDomain::Int16
            | ValueDomain::Int32
            | ValueDomain::Int64
            | ValueDomain::Uint8
            | ValueDomain::Uint16
            | ValueDomain::Uint32
            | ValueDomain::Uint64
    )
}

fn is_unsigned(domain: ValueDomain) -> bool {
    matches!(
        domain,
        ValueDomain::Uint8 | ValueDomain::Uint16 | ValueDomain::Uint32 | ValueDomain::Uint64
    )
}

fn comparable(left: ValueDomain, right: ValueDomain) -> bool {
    if left == right {
        return true;
    }
    if is_integer(left) && is_integer(right) {
        return true;
    }
    if is_float(left) && (is_float(right) || is_integer(right)) {
        return true;
    }
    if is_float(right) && is_integer(left) {
        return true;
    }
    matches!(
        (left, right),
        (ValueDomain::Utf8, ValueDomain::Bytes)
            | (ValueDomain::Bytes, ValueDomain::Utf8)
            | (ValueDomain::Utf8, ValueDomain::FixedString { .. })
            | (ValueDomain::FixedString { .. }, ValueDomain::Utf8)
            | (ValueDomain::FixedString { .. }, ValueDomain::FixedString { .. })
            | (ValueDomain::Timestamp, ValueDomain::DateTime)
            | (ValueDomain::DateTime, ValueDomain::Timestamp)
    )
}

fn coerce(
    expr: BoundExpr,
    domain: ValueDomain,
    span: Span,
) -> Result<BoundExpr, ClickHouseError> {
    match expr {
        BoundExpr::Literal(value) => coerce_value(value, domain, span).map(BoundExpr::Literal),
        // A signed literal parses as unary minus, so fold it before domain
        // checking or `-129` would look like `129` and pass an Int8 column.
        BoundExpr::Unary {
            op: UnaryOp::Neg,
            expr: inner,
        } => match *inner {
            BoundExpr::Literal(value) => {
                let value = negate_literal(value, span)?;
                coerce_value(value, domain, span).map(BoundExpr::Literal)
            }
            other => Ok(BoundExpr::Unary {
                op: UnaryOp::Neg,
                expr: Box::new(coerce(other, domain, span)?),
            }),
        },
        other => Ok(other),
    }
}

fn negate_literal(value: LiteralValue, span: Span) -> Result<LiteralValue, ClickHouseError> {
    match value {
        LiteralValue::Int(value) => value
            .checked_neg()
            .map(LiteralValue::Int)
            .ok_or_else(|| overflow(ValueDomain::Int64, span)),
        LiteralValue::UInt(value) => {
            if value <= i64::MAX as u64 {
                Ok(LiteralValue::Int(-(value as i64)))
            } else {
                Err(overflow(ValueDomain::Int64, span))
            }
        }
        LiteralValue::Float(value) => Ok(LiteralValue::Float(-value)),
        other => Err(ClickHouseError::type_mismatch(
            literal_domain(&other).report_name(),
            "signed number",
            span,
        )),
    }
}

fn coerce_value(
    value: LiteralValue,
    domain: ValueDomain,
    span: Span,
) -> Result<LiteralValue, ClickHouseError> {
    match (value, domain) {
        (LiteralValue::Int(value), domain) if is_integer(domain) => {
            check_integer(value, domain, span)
        }
        (LiteralValue::UInt(value), domain) if is_integer(domain) => {
            let value = i64::try_from(value).map_err(|_| overflow(domain, span))?;
            check_integer(value, domain, span)
        }
        (LiteralValue::Float(value), ValueDomain::Float64 | ValueDomain::Float32) => {
            if value.is_finite() {
                Ok(LiteralValue::Float(value))
            } else {
                Err(ClickHouseError::bad_arguments("non-finite float", span))
            }
        }
        (LiteralValue::Int(value), ValueDomain::Float64 | ValueDomain::Float32) => {
            Ok(LiteralValue::Float(value as f64))
        }
        (LiteralValue::UInt(value), ValueDomain::Float64 | ValueDomain::Float32) => {
            Ok(LiteralValue::Float(value as f64))
        }
        (LiteralValue::Float(value), domain) if is_integer(domain) => {
            if value.fract() == 0.0 && value >= i64::MIN as f64 && value <= i64::MAX as f64 {
                check_integer(value as i64, domain, span)
            } else {
                Err(overflow(domain, span))
            }
        }
        (LiteralValue::String(value), ValueDomain::Utf8 | ValueDomain::Bytes) => {
            Ok(LiteralValue::String(value))
        }
        (LiteralValue::String(value), ValueDomain::FixedString { len }) => {
            if value.len() > len as usize {
                return Err(ClickHouseError::bad_arguments(
                    format!("value is longer than FixedString({len})"),
                    span,
                ));
            }
            let mut bytes = vec![0u8; len as usize];
            bytes[..value.len()].copy_from_slice(value.as_bytes());
            Ok(LiteralValue::FixedString(bytes))
        }
        (LiteralValue::String(value), ValueDomain::Date) => {
            Ok(LiteralValue::Date(parse_date(&value, span)?))
        }
        (LiteralValue::String(value), ValueDomain::DateTime) => {
            Ok(LiteralValue::DateTime(parse_datetime(&value, span)?))
        }
        (value, _) => Err(ClickHouseError::type_mismatch(
            literal_domain(&value).report_name(),
            domain.report_name(),
            span,
        )),
    }
}

fn check_integer(value: i64, domain: ValueDomain, span: Span) -> Result<LiteralValue, ClickHouseError> {
    let fits = match domain {
        ValueDomain::Int8 => (-128..=127).contains(&value),
        ValueDomain::Int16 => (-32_768..=32_767).contains(&value),
        ValueDomain::Int32 => (i32::MIN as i64..=i32::MAX as i64).contains(&value),
        ValueDomain::Int64 => true,
        ValueDomain::Uint8 => (0..=255).contains(&value),
        ValueDomain::Uint16 => (0..=65_535).contains(&value),
        ValueDomain::Uint32 => (0..=u32::MAX as i64).contains(&value),
        ValueDomain::Uint64 => value >= 0,
        _ => false,
    };
    if !fits {
        return Err(overflow(domain, span));
    }
    if is_unsigned(domain) {
        Ok(LiteralValue::UInt(value as u64))
    } else {
        Ok(LiteralValue::Int(value))
    }
}

fn overflow(domain: ValueDomain, span: Span) -> ClickHouseError {
    ClickHouseError::bad_arguments(
        format!("value does not fit {}", domain.report_name()),
        span,
    )
}

fn default_literal(literal: &Literal, span: Span) -> Result<LiteralValue, ClickHouseError> {
    match literal {
        Literal::Integer(value) => {
            if *value < 0 {
                Ok(LiteralValue::Int(
                    i64::try_from(*value)
                        .map_err(|_| ClickHouseError::bad_arguments("value does not fit the column type", span))?,
                ))
            } else if *value <= i64::MAX as i128 {
                Ok(LiteralValue::Int(*value as i64))
            } else {
                Ok(LiteralValue::UInt(
                    u64::try_from(*value)
                        .map_err(|_| ClickHouseError::bad_arguments("value does not fit the column type", span))?,
                ))
            }
        }
        Literal::Float(value) => Ok(LiteralValue::Float(*value)),
        Literal::String(value) => Ok(LiteralValue::String(value.clone())),
        Literal::Date(value) => Ok(LiteralValue::Date(*value)),
        Literal::DateTime(value) => Ok(LiteralValue::DateTime(*value)),
        Literal::Null => Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            "NULL is not implemented (no Nullable in W1)",
            span,
        )),
    }
}

fn domain_for_type(ty: TypeName) -> ValueDomain {
    match ty {
        TypeName::UInt8 => ValueDomain::Uint8,
        TypeName::UInt16 => ValueDomain::Uint16,
        TypeName::UInt32 => ValueDomain::Uint32,
        TypeName::UInt64 => ValueDomain::Uint64,
        TypeName::Int8 => ValueDomain::Int8,
        TypeName::Int16 => ValueDomain::Int16,
        TypeName::Int32 => ValueDomain::Int32,
        TypeName::Int64 => ValueDomain::Int64,
        TypeName::Float64 => ValueDomain::Float64,
        TypeName::String => ValueDomain::Utf8,
        TypeName::Date => ValueDomain::Date,
        TypeName::DateTime => ValueDomain::DateTime,
        TypeName::FixedString(len) => ValueDomain::FixedString {
            len: u32::try_from(len).unwrap_or(u32::MAX),
        },
    }
}

fn find_column<'a>(
    descriptor: &'a ColumnarTableInfo,
    name: &str,
) -> Option<&'a ColumnDef> {
    descriptor.columns.iter().find(|column| column.name == name)
}

fn require_date_column(
    descriptor: &ColumnarTableInfo,
    ident: &Ident,
) -> Result<(), ClickHouseError> {
    let column = find_column(descriptor, &ident.name)
        .ok_or_else(|| ClickHouseError::unknown_identifier(&ident.name, ident.span))?;
    if matches!(column.domain, ValueDomain::Date | ValueDomain::DateTime) {
        Ok(())
    } else {
        Err(ClickHouseError::at(
            TYPE_MISMATCH,
            format!(
                "PARTITION BY column {} is {} but must be Date or DateTime",
                ident.name,
                column.domain.report_name()
            ),
            ident.span,
        ))
    }
}

fn check_table_name(
    name: &QualifiedName,
    descriptor: &ColumnarTableInfo,
) -> Result<(), ClickHouseError> {
    if let Some(database) = name.database() {
        if database != descriptor.database {
            return Err(ClickHouseError::unknown_database(database, name.span));
        }
    }
    if name.table() != descriptor.name {
        return Err(ClickHouseError::unknown_table(name.table(), Some(name.span)));
    }
    Ok(())
}

/// `T234`: map the ClickHouse `select_sequential_consistency` spelling onto the
/// product consistency vocabulary. `1`/`true`/`quorum` means quorum; `0`/`false`
/// means the local default; anything else is `36`.
fn sequential_consistency(
    value: &Literal,
    span: crate::span::Span,
) -> Result<&'static str, ClickHouseError> {
    let raw = match value {
        Literal::Integer(value) => match value {
            1 => return Ok("quorum"),
            0 => return Ok("local"),
            other => {
                return Err(ClickHouseError::at(
                    BAD_ARGUMENTS,
                    format!("unknown select_sequential_consistency {other}"),
                    span,
                ))
            }
        },
        Literal::String(value) => value.clone(),
        other => {
            return Err(ClickHouseError::at(
                BAD_ARGUMENTS,
                format!(
                    "select_sequential_consistency must be numeric, boolean or string, got {other:?}"
                ),
                span,
            ))
        }
    };
    match raw.trim().trim_matches('\'').to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" | "quorum" => Ok("quorum"),
        "0" | "false" | "off" | "no" | "local" => Ok("local"),
        "current_replica" => Ok("current_replica"),
        other => Err(ClickHouseError::at(
            BAD_ARGUMENTS,
            format!("unknown select_sequential_consistency {other}"),
            span,
        )),
    }
}

fn validate_settings(
    settings: &[Setting],
    is_ddl: bool,
) -> Result<(u32, BTreeMap<String, String>), ClickHouseError> {    let mut index_granularity = 8192u32;
    let mut map = BTreeMap::new();
    for setting in settings {
        match setting.name.name.to_ascii_uppercase().as_str() {
            "INDEX_GRANULARITY" => {
                let Literal::Integer(value) = setting.value else {
                    return Err(ClickHouseError::bad_arguments(
                        format!("setting {} must be an integer", setting.name.name),
                        setting.span,
                    ));
                };
                if !(1..=1_048_576).contains(&value) {
                    return Err(ClickHouseError::bad_arguments(
                        format!("setting index_granularity {} is out of range", value),
                        setting.span,
                    ));
                }
                index_granularity = value as u32;
                map.insert("index_granularity".into(), value.to_string());
            }
            "SPACESTORAGE_READ_CONSISTENCY" if !is_ddl => {
                let Literal::String(value) = &setting.value else {
                    return Err(ClickHouseError::bad_arguments(
                        "spacestorage_read_consistency must be a string",
                        setting.span,
                    ));
                };
                if !matches!(value.as_str(), "local" | "quorum" | "current_replica") {
                    return Err(ClickHouseError::bad_arguments(
                        format!("unknown read consistency {value}"),
                        setting.span,
                    ));
                }
                map.insert("spacestorage_read_consistency".into(), value.clone());
            }
            // `T234`: the ClickHouse spelling is an alias for
            // `spacestorage_read_consistency = 'quorum'` (numeric/boolean and
            // string forms). An unrecognised value stays `36`.
            "SELECT_SEQUENTIAL_CONSISTENCY" if !is_ddl => {
                let consistency = sequential_consistency(&setting.value, setting.span)?;
                // The product spelling wins if the client supplied both.
                map.entry("spacestorage_read_consistency".into())
                    .or_insert_with(|| consistency.to_string());
            }
            other => {
                return Err(ClickHouseError::bad_arguments(
                    format!("setting {other} is not supported"),
                    setting.span,
                ));
            }
        }
    }
    let _ = is_ddl;
    Ok((index_granularity, map))
}

fn collect_columns(expr: &BoundExpr, set: &mut BTreeSet<u16>) {
    match expr {
        BoundExpr::Column(ordinal) => {
            set.insert(*ordinal);
        }
        BoundExpr::Literal(_) => {}
        BoundExpr::Unary { expr, .. } => collect_columns(expr, set),
        BoundExpr::Binary { left, right, .. } => {
            collect_columns(left, set);
            collect_columns(right, set);
        }
        BoundExpr::Between {
            expr, low, high, ..
        } => {
            collect_columns(expr, set);
            collect_columns(low, set);
            collect_columns(high, set);
        }
        BoundExpr::InList { expr, list, .. } => {
            collect_columns(expr, set);
            for item in list {
                collect_columns(item, set);
            }
        }
    }
}

fn literal_text(literal: &Literal) -> String {
    match literal {
        Literal::Integer(value) => value.to_string(),
        Literal::Float(value) => value.to_string(),
        Literal::String(value) => value.clone(),
        Literal::Date(value) => value.to_string(),
        Literal::DateTime(value) => value.to_string(),
        Literal::Null => "NULL".into(),
    }
}

fn descriptor_table(columns: &[ColumnDef]) -> ColumnarTableInfo {
    ColumnarTableInfo {
        table_id: uuid::Uuid::nil(),
        namespace: String::new(),
        database: String::new(),
        name: String::new(),
        engine: "MergeTree".into(),
        columns: columns.to_vec(),
        order_by: Vec::new(),
        primary_key: Vec::new(),
        partition_by: PartitionSpec::None,
        schema_version: 1,
        index_granularity: 8192,
        settings: BTreeMap::new(),
        create_query: String::new(),
        source: TableSource::User {
            database: String::new(),
            table: String::new(),
        },
    }
}

/// Parse `YYYY-MM-DD` into days since the epoch.
fn parse_date(value: &str, span: Span) -> Result<i32, ClickHouseError> {
    let mut parts = value.split('-');
    let year: i32 = parts
        .next()
        .and_then(|part| part.parse().ok())
        .ok_or_else(|| ClickHouseError::bad_arguments(format!("invalid date {value}"), span))?;
    let month: u32 = parts
        .next()
        .and_then(|part| part.parse().ok())
        .ok_or_else(|| ClickHouseError::bad_arguments(format!("invalid date {value}"), span))?;
    let day: u32 = parts
        .next()
        .and_then(|part| part.parse().ok())
        .ok_or_else(|| ClickHouseError::bad_arguments(format!("invalid date {value}"), span))?;
    if parts.next().is_some()
        || !(1..=12).contains(&month)
        || day == 0
        || day > days_in_month(year, month)
    {
        return Err(ClickHouseError::bad_arguments(
            format!("invalid date {value}"),
            span,
        ));
    }
    Ok(days_from_civil(year, month, day) as i32)
}

fn parse_datetime(value: &str, span: Span) -> Result<i64, ClickHouseError> {
    if value.contains('.') {
        return Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            "fractional seconds are not implemented",
            span,
        ));
    }
    let (date, time) = value.split_once(' ').ok_or_else(|| {
        ClickHouseError::bad_arguments(format!("invalid datetime {value}"), span)
    })?;
    let days = parse_date(date, span)? as i64;
    let mut parts = time.split(':');
    let hour: i64 = parts
        .next()
        .and_then(|part| part.parse().ok())
        .ok_or_else(|| ClickHouseError::bad_arguments(format!("invalid datetime {value}"), span))?;
    let minute: i64 = parts
        .next()
        .and_then(|part| part.parse().ok())
        .ok_or_else(|| ClickHouseError::bad_arguments(format!("invalid datetime {value}"), span))?;
    let second: i64 = parts
        .next()
        .and_then(|part| part.parse().ok())
        .ok_or_else(|| ClickHouseError::bad_arguments(format!("invalid datetime {value}"), span))?;
    if parts.next().is_some() || hour > 23 || minute > 59 || second > 59 {
        return Err(ClickHouseError::bad_arguments(
            format!("invalid datetime {value}"),
            span,
        ));
    }
    Ok(days * 86_400 + hour * 3600 + minute * 60 + second)
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap(year) => 29,
        2 => 28,
        _ => 0,
    }
}

fn is_leap(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let year = year as i64 - i64::from(month <= 2);
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let month = month as i64;
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}
