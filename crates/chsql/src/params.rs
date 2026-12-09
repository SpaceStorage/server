//! Query-parameter binding (`FR-CH-021`).
//!
//! A ClickHouse client writes `{name:Type}` in statement text and sends the
//! value out of band (`param_name` on HTTP, the parameter packet on native).
//! Binding is a typed substitution **before** name resolution: the declared type
//! is parsed here, a missing value is `36 BAD_ARGUMENTS`, and a value that does
//! not fit the declared type is `53 TYPE_MISMATCH`. The binder then sees an
//! ordinary literal, so a parameter can never reach the engine unresolved.

use std::collections::BTreeMap;

use crate::ast::*;
use crate::refusal::{ClickHouseError, BAD_ARGUMENTS, NOT_IMPLEMENTED, TYPE_MISMATCH};

/// The values a transport collected, keyed by the name written in `{name:Type}`
/// (without the `param_` HTTP prefix).
pub type ParameterValues = BTreeMap<String, String>;

/// Replace every `{name:Type}` in `statement` with a typed literal. All
/// parameters are resolved before execution starts, so a failure leaves no
/// statement half-applied.
pub fn resolve(
    statement: &mut Statement<StatementKind>,
    values: &ParameterValues,
) -> Result<(), ClickHouseError> {
    match &mut statement.node {
        StatementKind::Select(select) => resolve_select(select, values),
        StatementKind::Insert(insert) => match &mut insert.source {
            InsertSource::Values(rows) => {
                for row in rows {
                    for expr in row {
                        resolve_expr(expr, values)?;
                    }
                }
                Ok(())
            }
            InsertSource::Select(select) => resolve_select(select, values),
            InsertSource::Format { .. } => Ok(()),
        },
        StatementKind::Explain { statement, .. } => resolve(statement.as_mut(), values),
        StatementKind::CreateView(create) => resolve_select(&mut create.query, values),
        StatementKind::CreateMaterializedView(create) => {
            resolve_select(&mut create.query, values)
        }
        StatementKind::CreateDictionary(_) | StatementKind::ReloadDictionary(_) => Ok(()),
        StatementKind::CreateIndex(_) => Ok(()),
        StatementKind::AlterTable(alter) => {
            for command in &mut alter.commands {
                match command {
                    AlterCommand::Update {
                        assignments,
                        predicate,
                        ..
                    } => {
                        for assignment in assignments {
                            resolve_expr(&mut assignment.expr, values)?;
                        }
                        if let Some(predicate) = predicate {
                            resolve_expr(predicate, values)?;
                        }
                    }
                    AlterCommand::Delete { predicate, .. } => {
                        resolve_expr(predicate, values)?;
                    }
                    AlterCommand::MaterializeTtl { .. } => {}
                    AlterCommand::Projection { query, .. } => {
                        if let Some(query) = query {
                            resolve_select(query, values)?;
                        }
                    }
                    AlterCommand::MovePartition { .. }
                    | AlterCommand::DetachPartition { .. }
                    | AlterCommand::DropPartition { .. }
                    | AlterCommand::AttachPartition { .. }
                    | AlterCommand::ReplacePartition { .. }
                    | AlterCommand::FetchPartition { .. }
                    | AlterCommand::ModifyColumn { .. } => {}
                }
            }
            Ok(())
        }
        StatementKind::RenameTable { .. }
        | StatementKind::ExchangeTables { .. }
        | StatementKind::CreateTable(_)
        | StatementKind::DropTable(_)
        | StatementKind::TruncateTable(_)
        | StatementKind::DescribeTable { .. }
        | StatementKind::ShowTables { .. }
        | StatementKind::ShowCreateTable { .. }
        | StatementKind::ShowColumns { .. }
        | StatementKind::ShowDatabases { .. }
        | StatementKind::ShowSettings { .. }
        | StatementKind::ShowProcesslist { .. }
        | StatementKind::ExistsTable { .. }
        | StatementKind::ExistsDatabase { .. }
        | StatementKind::Set { .. } => Ok(()),
    }
}

fn resolve_select(
    select: &mut Select,
    values: &ParameterValues,
) -> Result<(), ClickHouseError> {
    for cte in &mut select.ctes {
        resolve_select(&mut cte.query, values)?;
    }
    resolve_source(&mut select.from, values)?;
    for join in &mut select.joins {
        resolve_source(&mut join.source, values)?;
        if let Some(on) = &mut join.on {
            resolve_expr(on, values)?;
        }
    }
    for arm in &mut select.set_ops {
        resolve_select(&mut arm.select, values)?;
    }
    for item in &mut select.projection {
        match item {
            SelectItem::Wildcard | SelectItem::WildcardExcept(_) | SelectItem::Columns(_) => {}
            SelectItem::Column { .. } => {}
            SelectItem::Expression { expr, .. } => resolve_expr(expr, values)?,
            SelectItem::WildcardReplace(replacements) => {
                for (expr, _) in replacements {
                    resolve_expr(expr, values)?;
                }
            }
        }
    }
    if let Some(expr) = &mut select.prewhere {
        resolve_expr(expr, values)?;
    }
    if let Some(expr) = &mut select.filter {
        resolve_expr(expr, values)?;
    }
    for expr in &mut select.group_by {
        resolve_expr(expr, values)?;
    }
    if let Some(expr) = &mut select.having {
        resolve_expr(expr, values)?;
    }
    for order in &mut select.order_by {
        resolve_expr(&mut order.expr, values)?;
    }
    Ok(())
}

fn resolve_source(source: &mut FromSource, values: &ParameterValues) -> Result<(), ClickHouseError> {
    match source {
        FromSource::Table { .. } | FromSource::None => Ok(()),
        FromSource::Subquery { query, .. } => resolve_select(query, values),
        FromSource::TableFunction { args, .. } => {
            for arg in args {
                resolve_expr(arg, values)?;
            }
            Ok(())
        }
    }
}

/// Substitution for one expression tree. Every nested `SELECT` is walked so a
/// parameter inside a subquery, CTE or window spec is bound too.
pub fn resolve_expr(expr: &mut Expr, values: &ParameterValues) -> Result<(), ClickHouseError> {
    match expr {
        Expr::Parameter { name, ty, span } => {
            let raw = values.get(&name.name).ok_or_else(|| {
                ClickHouseError::at(
                    BAD_ARGUMENTS,
                    format!("parameter {} is not bound", name.name),
                    *span,
                )
            })?;
            *expr = Expr::Literal(literal_for(&name.name, ty.clone(), raw, *span)?, *span);
            Ok(())
        }
        Expr::Literal(..) | Expr::Column(_) => Ok(()),
        Expr::Cast { expr, .. } => resolve_expr(expr, values),
        Expr::Subquery(select, _) => resolve_select(select, values),
        Expr::Exists { subquery, .. } => resolve_select(subquery, values),
        Expr::InSubquery { expr, subquery, .. } => {
            resolve_expr(expr, values)?;
            resolve_select(subquery, values)
        }
        Expr::Function { args, over, .. } => {
            for arg in args {
                resolve_expr(arg, values)?;
            }
            if let Some(window) = over {
                for expr in &mut window.partition_by {
                    resolve_expr(expr, values)?;
                }
                for order in &mut window.order_by {
                    resolve_expr(&mut order.expr, values)?;
                }
            }
            Ok(())
        }
        Expr::Unary { expr, .. } => resolve_expr(expr, values),
        Expr::Binary { left, right, .. } => {
            resolve_expr(left, values)?;
            resolve_expr(right, values)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            resolve_expr(expr, values)?;
            resolve_expr(low, values)?;
            resolve_expr(high, values)
        }
        Expr::InList { expr, list, .. } => {
            resolve_expr(expr, values)?;
            for item in list {
                resolve_expr(item, values)?;
            }
            Ok(())
        }
    }
}

fn literal_for(
    name: &str,
    ty: TypeName,
    raw: &str,
    span: Span,
) -> Result<Literal, ClickHouseError> {
    let mismatch = |expected: &str| {
        ClickHouseError::at(
            TYPE_MISMATCH,
            format!("parameter {name} value is not {expected}"),
            span,
        )
    };
    let integer = |low: i128, high: i128, expected: &str| {
        raw.trim()
            .parse::<i128>()
            .ok()
            .filter(|value| (low..=high).contains(value))
            .map(Literal::Integer)
            .ok_or_else(|| mismatch(expected))
    };
    match ty {
        TypeName::UInt8 => integer(0, i128::from(u8::MAX), "UInt8"),
        TypeName::UInt16 => integer(0, i128::from(u16::MAX), "UInt16"),
        TypeName::UInt32 => integer(0, i128::from(u32::MAX), "UInt32"),
        TypeName::UInt64 => integer(0, u64::MAX as i128, "UInt64"),
        TypeName::Int8 => integer(i128::from(i8::MIN), i128::from(i8::MAX), "Int8"),
        TypeName::Int16 => integer(i128::from(i16::MIN), i128::from(i16::MAX), "Int16"),
        TypeName::Int32 => integer(i128::from(i32::MIN), i128::from(i32::MAX), "Int32"),
        TypeName::Int64 => integer(i128::from(i64::MIN), i128::from(i64::MAX), "Int64"),
        TypeName::Float64 => raw
            .trim()
            .parse::<f64>()
            .map(Literal::Float)
            .map_err(|_| mismatch("Float64")),
        TypeName::String => Ok(Literal::String(raw.to_string())),
        TypeName::FixedString(len) => {
            if raw.len() as u64 > len {
                Err(mismatch(&format!("FixedString({len})")))
            } else {
                Ok(Literal::String(raw.to_string()))
            }
        }
        TypeName::Date => crate::sema::parse_date(raw.trim(), span)
            .map(Literal::Date)
            .map_err(|_| mismatch("Date")),
        TypeName::DateTime => crate::sema::parse_datetime(raw.trim(), span)
            .map(Literal::DateTime)
            .map_err(|_| mismatch("DateTime")),
        TypeName::UInt128 => raw
            .trim()
            .parse::<u128>()
            .ok()
            .filter(|value| *value <= i128::MAX as u128)
            .map(|value| Literal::Integer(value as i128))
            .ok_or_else(|| mismatch("UInt128")),
        TypeName::Int128 => integer(i128::MIN, i128::MAX, "Int128"),
        TypeName::UInt256 => Ok(Literal::String(raw.to_string())),
        TypeName::Int256 => integer(i128::MIN, i128::MAX, "Int256"),
        TypeName::Float32 => raw
            .trim()
            .parse::<f32>()
            .map(|value| Literal::Float(f64::from(value)))
            .map_err(|_| mismatch("Float32")),
        TypeName::Bool => match raw.trim().to_ascii_lowercase().as_str() {
            "0" | "false" => Ok(Literal::Integer(0)),
            "1" | "true" => Ok(Literal::Integer(1)),
            _ => Err(mismatch("Bool")),
        },
        TypeName::Uuid
        | TypeName::Ipv4
        | TypeName::Ipv6
        | TypeName::Decimal { .. }
        | TypeName::Enum8(_)
        | TypeName::Enum16(_)
        | TypeName::Point
        | TypeName::Ring
        | TypeName::Polygon
        | TypeName::MultiPolygon => Ok(Literal::String(raw.to_string())),
        TypeName::Date32 => crate::sema::parse_date(raw.trim(), span)
            .map(Literal::Date)
            .map_err(|_| mismatch("Date32")),
        TypeName::DateTime64 { .. } => crate::sema::parse_datetime(raw.trim(), span)
            .map(Literal::DateTime)
            .map_err(|_| mismatch("DateTime64")),
        TypeName::Nullable(inner) => {
            if raw.trim().eq_ignore_ascii_case("NULL") {
                Ok(Literal::Null)
            } else {
                literal_for(name, *inner, raw, span)
            }
        }
        TypeName::LowCardinality(inner) => literal_for(name, *inner, raw, span),
        TypeName::Array(_) | TypeName::Tuple(..) | TypeName::Map(..) | TypeName::Nested(_) => Err(
            ClickHouseError::at(
                NOT_IMPLEMENTED,
                format!(
                    "parameter {name} has a composite type; composite parameters are not supported yet"
                ),
                span,
            ),
        ),
        TypeName::Json { .. } | TypeName::Variant(_) | TypeName::Dynamic { .. } => {
            Ok(Literal::String(raw.to_string()))
        }
        TypeName::AggregateFunction { .. } | TypeName::SimpleAggregateFunction { .. } => Err(
            ClickHouseError::at(
                NOT_IMPLEMENTED,
                format!("parameter {name} has an aggregate-state type; parameters cannot be states"),
                span,
            ),
        ),
    }
}
