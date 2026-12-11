//! Lowering from MongoDB `find` / `aggregate` to `RelationalPlan`.
//!
//! **The handler only lowers.** Predicate evaluation, BSON comparison, sorting,
//! and aggregation live in `crates/query/src/document_scan.rs`; this module
//! produces IR nodes and nothing else (plan.md Query, research R5).
//!
//! A name that is not on the closed operator list is `not_supported:<name>`
//! (code 40324) before any plan is executed (contracts/operators.md).

use std::collections::BTreeMap;

use bson::{Bson, Document};

use spacestorage_query::columnar_ir::{ReadConsistency, TableSource};
use spacestorage_query::catalog_exec::SharedCatalog;
use spacestorage_query::relational::{
    AggregateCall, AggregateNode, ArrayJoinItem, ArrayJoinNode, BinaryOp, ColumnRef, Expr,
    FilterNode, GroupSets, JoinNode, LimitNode, LiteralValue, ProjectNode, Projection,
    RelationalNode, RelationalPlan, ScanNode, SortKey, SortNode, UnaryOp, IR_VERSION,
};
use spacestorage_types::{L3Model, ValueDomain};

use crate::error::{MongoError, LOCATION_40324};

/// Closed `Expr::Call` names this protocol may emit (contracts/operators.md).
pub const MDB_CALLS: &[&str] = &[
    "mdb_exists",
    "mdb_type",
    "mdb_regex",
    "mdb_size",
    "mdb_elem_match",
];

/// Closed aggregation stages (`contracts/operators.md`).
pub const CLOSED_STAGES: &[&str] = &[
    "$match", "$project", "$addFields", "$unset", "$group", "$sort", "$limit", "$skip", "$unwind",
    "$lookup", "$count", "$sortByCount",
];

/// True when `name` is a stage this protocol lowers.
pub fn is_closed_stage(name: &str) -> bool {
    CLOSED_STAGES.contains(&name)
}

/// True when `name` is a `mdb_*` call this protocol emits.
pub fn is_mdb_call(name: &str) -> bool {
    MDB_CALLS.contains(&name)
}

/// The lowerer's refusal for an unlisted operator or stage.
pub fn refuse_operator(name: &str) -> MongoError {
    MongoError::new(LOCATION_40324, format!("not_supported:{name}"))
}

fn column(name: &str) -> Expr {
    Expr::Column(ColumnRef {
        relation: None,
        name: name.to_string(),
        ordinal: 0,
    })
}

fn literal(value: &Bson) -> Expr {
    Expr::Literal(LiteralValue::Bson(
        spacestorage_query::document_scan::bson_value_bytes(value),
    ))
}

fn call(function: &str, args: Vec<Expr>) -> Expr {
    Expr::Call {
        function: function.to_string(),
        args,
        domain: ValueDomain::Bool,
    }
}

/// Lower a MongoDB filter document to one predicate expression.
pub fn lower_filter(filter: &Document) -> Result<Expr, MongoError> {
    if filter.is_empty() {
        return Ok(Expr::Literal(LiteralValue::Bool(true)));
    }
    let mut predicates = Vec::new();
    for (key, value) in filter {
        match key.as_str() {
            "$and" => predicates.push(lower_and(value)?),
            "$or" => predicates.push(lower_or(value)?),
            "$nor" => predicates.push(Expr::Unary {
                op: UnaryOp::Not,
                expr: Box::new(lower_or(value)?),
            }),
            // Comments are metadata, not a predicate.
            "$comment" => {}
            other if other.starts_with('$') => return Err(refuse_operator(other)),
            field => predicates.push(lower_field(field, value)?),
        }
    }
    Ok(and_all(predicates))
}

fn and_all(mut predicates: Vec<Expr>) -> Expr {
    if predicates.is_empty() {
        return Expr::Literal(LiteralValue::Bool(true));
    }
    let mut acc = predicates.remove(0);
    for predicate in predicates {
        acc = Expr::Binary {
            op: BinaryOp::And,
            left: Box::new(acc),
            right: Box::new(predicate),
        };
    }
    acc
}

fn or_all(mut predicates: Vec<Expr>) -> Expr {
    if predicates.is_empty() {
        return Expr::Literal(LiteralValue::Bool(false));
    }
    let mut acc = predicates.remove(0);
    for predicate in predicates {
        acc = Expr::Binary {
            op: BinaryOp::Or,
            left: Box::new(acc),
            right: Box::new(predicate),
        };
    }
    acc
}

fn lower_and(value: &Bson) -> Result<Expr, MongoError> {
    let Bson::Array(items) = value else {
        return Err(refuse_operator("$and"));
    };
    let mut predicates = Vec::new();
    for item in items {
        let Bson::Document(doc) = item else {
            return Err(refuse_operator("$and"));
        };
        predicates.push(lower_filter(doc)?);
    }
    Ok(and_all(predicates))
}

fn lower_or(value: &Bson) -> Result<Expr, MongoError> {
    let Bson::Array(items) = value else {
        return Err(refuse_operator("$or"));
    };
    let mut predicates = Vec::new();
    for item in items {
        let Bson::Document(doc) = item else {
            return Err(refuse_operator("$or"));
        };
        predicates.push(lower_filter(doc)?);
    }
    Ok(or_all(predicates))
}

fn lower_field(field: &str, value: &Bson) -> Result<Expr, MongoError> {
    let Bson::Document(operators) = value else {
        return Ok(Expr::Binary {
            op: BinaryOp::Eq,
            left: Box::new(column(field)),
            right: Box::new(literal(value)),
        });
    };
    if !operators.keys().any(|key| key.starts_with('$')) {
        // A document literal is an equality match, not an operator document.
        return Ok(Expr::Binary {
            op: BinaryOp::Eq,
            left: Box::new(column(field)),
            right: Box::new(literal(value)),
        });
    }
    let options = operators.get_str("$options").ok();
    let mut predicates = Vec::new();
    for (operator, argument) in operators {
        match operator.as_str() {
            "$options" => {}
            "$eq" => predicates.push(Expr::Binary {
                op: BinaryOp::Eq,
                left: Box::new(column(field)),
                right: Box::new(literal(argument)),
            }),
            "$ne" => predicates.push(Expr::Binary {
                op: BinaryOp::NotEq,
                left: Box::new(column(field)),
                right: Box::new(literal(argument)),
            }),
            "$gt" => predicates.push(Expr::Binary {
                op: BinaryOp::Gt,
                left: Box::new(column(field)),
                right: Box::new(literal(argument)),
            }),
            "$gte" => predicates.push(Expr::Binary {
                op: BinaryOp::GtEq,
                left: Box::new(column(field)),
                right: Box::new(literal(argument)),
            }),
            "$lt" => predicates.push(Expr::Binary {
                op: BinaryOp::Lt,
                left: Box::new(column(field)),
                right: Box::new(literal(argument)),
            }),
            "$lte" => predicates.push(Expr::Binary {
                op: BinaryOp::LtEq,
                left: Box::new(column(field)),
                right: Box::new(literal(argument)),
            }),
            "$in" => predicates.push(Expr::InList {
                expr: Box::new(column(field)),
                list: lower_in_list(argument, "$in")?,
                negated: false,
            }),
            "$nin" => predicates.push(Expr::InList {
                expr: Box::new(column(field)),
                list: lower_in_list(argument, "$nin")?,
                negated: true,
            }),
            "$exists" => {
                let want = match argument {
                    Bson::Boolean(value) => *value,
                    _ => return Err(refuse_operator("$exists")),
                };
                predicates.push(call(
                    "mdb_exists",
                    vec![column(field), Expr::Literal(LiteralValue::Bool(want))],
                ));
            }
            "$type" => predicates.push(call(
                "mdb_type",
                vec![column(field), literal(argument)],
            )),
            "$regex" => {
                let pattern = match argument {
                    Bson::String(text) => text.clone(),
                    Bson::RegularExpression(regex) => regex.pattern.as_str().to_string(),
                    _ => return Err(refuse_operator("$regex")),
                };
                validate_regex(&pattern, options.unwrap_or(""))?;
                predicates.push(call(
                    "mdb_regex",
                    vec![
                        column(field),
                        Expr::Literal(LiteralValue::String(pattern)),
                        Expr::Literal(LiteralValue::String(options.unwrap_or("").to_string())),
                    ],
                ));
            }
            "$size" => predicates.push(call("mdb_size", vec![column(field), literal(argument)])),
            "$elemMatch" => {
                let Bson::Document(element) = argument else {
                    return Err(refuse_operator("$elemMatch"));
                };
                reject_nested_elem_match(element)?;
                predicates.push(call(
                    "mdb_elem_match",
                    vec![column(field), lower_filter(element)?],
                ));
            }
            "$not" => {
                let inner = match argument {
                    Bson::Document(inner) => lower_field(field, &Bson::Document(inner.clone()))?,
                    Bson::RegularExpression(regex) => {
                        let pattern = regex.pattern.as_str().to_string();
                        validate_regex(&pattern, regex.options.as_str())?;
                        call(
                            "mdb_regex",
                            vec![
                                column(field),
                                Expr::Literal(LiteralValue::String(pattern)),
                                Expr::Literal(LiteralValue::String(
                                    regex.options.as_str().to_string(),
                                )),
                            ],
                        )
                    }
                    _ => return Err(refuse_operator("$not")),
                };
                predicates.push(Expr::Unary {
                    op: UnaryOp::Not,
                    expr: Box::new(inner),
                });
            }
            other => return Err(refuse_operator(other)),
        }
    }
    Ok(and_all(predicates))
}

fn lower_in_list(value: &Bson, operator: &str) -> Result<Vec<Expr>, MongoError> {
    let Bson::Array(items) = value else {
        return Err(refuse_operator(operator));
    };
    Ok(items.iter().map(literal).collect())
}

fn reject_nested_elem_match(doc: &Document) -> Result<(), MongoError> {
    for value in doc.values() {
        if let Bson::Document(inner) = value {
            if inner.contains_key("$elemMatch") {
                return Err(refuse_operator("$elemMatch"));
            }
            reject_nested_elem_match(inner)?;
        }
    }
    Ok(())
}

fn validate_regex(pattern: &str, options: &str) -> Result<(), MongoError> {
    let mut builder = regex::RegexBuilder::new(pattern);
    for flag in options.chars() {
        match flag {
            'i' => {
                builder.case_insensitive(true);
            }
            'm' => {
                builder.multi_line(true);
            }
            's' => {
                builder.dot_matches_new_line(true);
            }
            'x' => {
                builder.ignore_whitespace(true);
            }
            _ => return Err(refuse_operator("$regex")),
        }
    }
    builder
        .build()
        .map(|_| ())
        .map_err(|_| refuse_operator("$regex"))
}

/// Equality predicates a filter constrains, in the form the scan reads for
/// index-prefix selection (top-level fields; `$and` is flattened).
///
/// This is a pushdown hint only: the full filter still lowers to a `Filter`
/// node, so the predicate set can never change an answer.
pub fn equality_predicates(filter: &Document) -> Vec<Expr> {
    let mut out = Vec::new();
    collect_equalities(filter, &mut out);
    out
}

fn collect_equalities(filter: &Document, out: &mut Vec<Expr>) {
    for (key, value) in filter {
        match key.as_str() {
            "$and" => {
                if let Bson::Array(items) = value {
                    for item in items {
                        if let Bson::Document(document) = item {
                            collect_equalities(document, out);
                        }
                    }
                }
            }
            other if other.starts_with('$') => {}
            field => {
                let equality = match value {
                    Bson::Document(operators) => {
                        let operator_document =
                            operators.keys().any(|name| name.starts_with('$'));
                        if !operator_document {
                            Some(value)
                        } else if operators.len() == 1 {
                            operators.get("$eq")
                        } else {
                            None
                        }
                    }
                    other => Some(other),
                };
                if let Some(value) = equality {
                    out.push(Expr::Binary {
                        op: BinaryOp::Eq,
                        left: Box::new(column(field)),
                        right: Box::new(literal(value)),
                    });
                }
            }
        }
    }
}

/// Build the lowered plan for one `aggregate` pipeline (T072).
///
/// Stages are lowered in pipeline order to the closed node set of
/// `contracts/operators.md`; every unlisted stage is refused by name before
/// the plan exists, so nothing executes and nothing is returned.
pub fn aggregate_plan(
    catalog: &SharedCatalog,
    namespace: &str,
    collection: &str,
    pipeline: &[Document],
) -> Result<RelationalPlan, MongoError> {
    let mut settings = BTreeMap::new();
    let first_match = pipeline
        .first()
        .and_then(|stage| stage.get_document("$match").ok());
    let scan = RelationalNode::Scan(ScanNode {
        source: TableSource::User {
            database: namespace.to_string(),
            table: collection.to_string(),
        },
        projection: Vec::new(),
        alias: None,
        final_state: false,
        predicates: first_match.map(equality_predicates).unwrap_or_default(),
        sample: None,
    });
    let mut root = scan;
    let mut lookups = 0usize;
    for stage in pipeline {
        root = lower_stage(
            root,
            stage,
            namespace,
            catalog,
            &mut settings,
            &mut lookups,
        )?;
    }
    Ok(RelationalPlan {
        ir_version: IR_VERSION,
        namespace: namespace.to_string(),
        database: Some(namespace.to_string()),
        table: collection.to_string(),
        root,
        read_consistency: ReadConsistency::Local,
        settings,
    })
}

fn lower_stage(
    input: RelationalNode,
    stage: &Document,
    database: &str,
    catalog: &SharedCatalog,
    settings: &mut BTreeMap<String, String>,
    lookups: &mut usize,
) -> Result<RelationalNode, MongoError> {
    let Some((name, argument)) = stage.iter().next() else {
        return Err(refuse_operator("aggregate"));
    };
    if stage.len() != 1 {
        return Err(refuse_operator(name));
    }
    match name.as_str() {
        "$match" => {
            let document = argument.as_document().ok_or_else(|| refuse_operator("$match"))?;
            Ok(RelationalNode::Filter(FilterNode {
                input: Box::new(input),
                predicate: lower_filter(document)?,
            }))
        }
        "$project" => {
            let document = argument
                .as_document()
                .ok_or_else(|| refuse_operator("$project"))?;
            let items = lower_aggregate_projection(document, settings)?;
            Ok(RelationalNode::Project(ProjectNode {
                input: Box::new(input),
                items,
            }))
        }
        "$addFields" => {
            let document = argument
                .as_document()
                .ok_or_else(|| refuse_operator("$addFields"))?;
            let mut items = Vec::new();
            for (field, value) in document {
                items.push(Projection {
                    expr: lower_aggregate_expr(value)?,
                    alias: Some(field.clone()),
                });
            }
            settings.insert("mdb.projection.keep_all".into(), "1".into());
            Ok(RelationalNode::Project(ProjectNode {
                input: Box::new(input),
                items,
            }))
        }
        "$unset" => {
            let fields = match argument {
                Bson::String(field) => vec![field.clone()],
                Bson::Array(items) => items
                    .iter()
                    .map(|item| match item {
                        Bson::String(field) => Ok(field.clone()),
                        _ => Err(refuse_operator("$unset")),
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                _ => return Err(refuse_operator("$unset")),
            };
            settings.insert("mdb.projection.exclude".into(), fields.join(","));
            Ok(RelationalNode::Project(ProjectNode {
                input: Box::new(input),
                items: Vec::new(),
            }))
        }
        "$group" => lower_group(input, argument),
        "$sort" => {
            let document = argument.as_document().ok_or_else(|| refuse_operator("$sort"))?;
            Ok(RelationalNode::Sort(SortNode {
                input: Box::new(input),
                keys: lower_sort(document)?,
                limit: None,
                offset: 0,
                with_ties: false,
            }))
        }
        "$limit" => {
            let limit = aggregate_integer(argument, "$limit")?;
            Ok(RelationalNode::Limit(LimitNode {
                input: Box::new(input),
                limit,
                offset: 0,
            }))
        }
        "$skip" => {
            let skip = aggregate_integer(argument, "$skip")?;
            Ok(RelationalNode::Limit(LimitNode {
                input: Box::new(input),
                limit: u64::MAX,
                offset: skip,
            }))
        }
        "$unwind" => lower_unwind(input, argument),
        "$lookup" => lower_lookup(input, argument, database, catalog, settings, lookups),
        "$count" => {
            let field = argument.as_str().ok_or_else(|| refuse_operator("$count"))?;
            if field.is_empty() {
                return Err(refuse_operator("$count"));
            }
            Ok(RelationalNode::Aggregate(AggregateNode {
                input: Box::new(input),
                group_by: Vec::new(),
                aggregates: vec![AggregateCall {
                    function: "count".into(),
                    args: Vec::new(),
                    distinct: false,
                    alias: None,
                    limit: None,
                    output_state: false,
                }],
                outputs: vec![Projection {
                    expr: Expr::AggregateRef(0),
                    alias: Some(field.to_string()),
                }],
                having: None,
                sets: GroupSets::None,
                with_totals: false,
                distinct: false,
            }))
        }
        "$sortByCount" => {
            let key = lower_aggregate_expr(argument)?;
            let aggregate = RelationalNode::Aggregate(AggregateNode {
                input: Box::new(input),
                group_by: vec![key],
                aggregates: vec![AggregateCall {
                    function: "count".into(),
                    args: Vec::new(),
                    distinct: false,
                    alias: None,
                    limit: None,
                    output_state: false,
                }],
                outputs: vec![
                    Projection {
                        expr: Expr::GroupKey(0),
                        alias: Some("_id".into()),
                    },
                    Projection {
                        expr: Expr::AggregateRef(0),
                        alias: Some("count".into()),
                    },
                ],
                having: None,
                sets: GroupSets::None,
                with_totals: false,
                distinct: false,
            });
            Ok(RelationalNode::Sort(SortNode {
                input: Box::new(aggregate),
                keys: vec![SortKey {
                    expr: column("count"),
                    descending: true,
                }],
                limit: None,
                offset: 0,
                with_ties: false,
            }))
        }
        other => Err(refuse_operator(other)),
    }
}

fn aggregate_integer(value: &Bson, stage: &str) -> Result<u64, MongoError> {
    match value {
        Bson::Int32(v) if *v >= 0 => Ok(*v as u64),
        Bson::Int64(v) if *v >= 0 => Ok(*v as u64),
        Bson::Double(v) if *v >= 0.0 => Ok(*v as u64),
        _ => Err(refuse_operator(stage)),
    }
}

/// `$project` / `$addFields` expression: a field path, a literal, or a find
/// comparison operator used as a boolean (contracts/operators.md).
fn lower_aggregate_expr(value: &Bson) -> Result<Expr, MongoError> {
    match value {
        Bson::String(text) if text.starts_with('$') => Ok(column(&text[1..])),
        Bson::Document(document) if document.keys().any(|key| key.starts_with('$')) => {
            if document.len() != 1 {
                return Err(refuse_operator("expression"));
            }
            let (operator, argument) = document.iter().next().expect("checked non-empty");
            match operator.as_str() {
                "$eq" | "$ne" | "$lt" | "$lte" | "$gt" | "$gte" => {
                    let Bson::Array(items) = argument else {
                        return Err(refuse_operator(operator));
                    };
                    if items.len() != 2 {
                        return Err(refuse_operator(operator));
                    }
                    let op = match operator.as_str() {
                        "$eq" => BinaryOp::Eq,
                        "$ne" => BinaryOp::NotEq,
                        "$lt" => BinaryOp::Lt,
                        "$lte" => BinaryOp::LtEq,
                        "$gt" => BinaryOp::Gt,
                        _ => BinaryOp::GtEq,
                    };
                    Ok(Expr::Binary {
                        op,
                        left: Box::new(lower_aggregate_expr(&items[0])?),
                        right: Box::new(lower_aggregate_expr(&items[1])?),
                    })
                }
                "$and" | "$or" => {
                    let Bson::Array(items) = argument else {
                        return Err(refuse_operator(operator));
                    };
                    let op = if operator == "$and" {
                        BinaryOp::And
                    } else {
                        BinaryOp::Or
                    };
                    let mut lowered = Vec::new();
                    for item in items {
                        lowered.push(lower_aggregate_expr(item)?);
                    }
                    let mut iter = lowered.into_iter();
                    let Some(mut acc) = iter.next() else {
                        return Err(refuse_operator(operator));
                    };
                    for next in iter {
                        acc = Expr::Binary {
                            op,
                            left: Box::new(acc),
                            right: Box::new(next),
                        };
                    }
                    Ok(acc)
                }
                "$not" => Ok(Expr::Unary {
                    op: UnaryOp::Not,
                    expr: Box::new(lower_aggregate_expr(argument)?),
                }),
                other => Err(refuse_operator(other)),
            }
        }
        other => Ok(literal(other)),
    }
}

fn lower_aggregate_projection(
    projection: &Document,
    settings: &mut BTreeMap<String, String>,
) -> Result<Vec<Projection>, MongoError> {
    let mut include: Vec<Projection> = Vec::new();
    let mut computed: Vec<Projection> = Vec::new();
    let mut exclude: Vec<String> = Vec::new();
    let mut keep_id = true;
    for (field, value) in projection {
        match value {
            Bson::Int32(1) | Bson::Int64(1) | Bson::Boolean(true) => include.push(Projection {
                expr: column(field),
                alias: Some(field.clone()),
            }),
            Bson::Double(v) if *v == 1.0 => include.push(Projection {
                expr: column(field),
                alias: Some(field.clone()),
            }),
            Bson::Int32(0) | Bson::Int64(0) | Bson::Boolean(false) => {
                if field == "_id" {
                    keep_id = false;
                } else {
                    exclude.push(field.clone());
                }
            }
            Bson::Double(v) if *v == 0.0 => {
                if field == "_id" {
                    keep_id = false;
                } else {
                    exclude.push(field.clone());
                }
            }
            other => computed.push(Projection {
                expr: lower_aggregate_expr(other)?,
                alias: Some(field.clone()),
            }),
        }
    }
    if include.is_empty() && computed.is_empty() {
        settings.insert("mdb.projection.exclude".into(), exclude.join(","));
        return Ok(Vec::new());
    }
    if !exclude.is_empty() {
        return Err(refuse_operator("projection"));
    }
    let mut items = Vec::new();
    if keep_id
        && !include.iter().any(|item| item.alias.as_deref() == Some("_id"))
        && !computed.iter().any(|item| item.alias.as_deref() == Some("_id"))
    {
        items.push(Projection {
            expr: column("_id"),
            alias: Some("_id".into()),
        });
    }
    items.extend(include);
    items.extend(computed);
    Ok(items)
}

fn lower_group(input: RelationalNode, argument: &Bson) -> Result<RelationalNode, MongoError> {
    let document = argument
        .as_document()
        .ok_or_else(|| refuse_operator("$group"))?;
    let Some(id) = document.get("_id") else {
        return Err(refuse_operator("$group"));
    };
    let mut group_by = Vec::new();
    match id {
        Bson::Null => {}
        Bson::String(text) if text.starts_with('$') => {
            group_by.push(column(&text[1..]));
        }
        other => group_by.push(lower_aggregate_expr(other)?),
    }
    let mut aggregates = Vec::new();
    let mut outputs = vec![Projection {
        expr: Expr::GroupKey(0),
        alias: Some("_id".into()),
    }];
    for (field, spec) in document {
        if field == "_id" {
            continue;
        }
        let Bson::Document(accumulator) = spec else {
            return Err(refuse_operator("$group"));
        };
        if accumulator.len() != 1 {
            return Err(refuse_operator("$group"));
        }
        let (operator, argument) = accumulator.iter().next().expect("checked non-empty");
        let (function, argument_expr) = match operator.as_str() {
            "$sum" => match argument {
                // `$sum: 1` counts rows; the document executor's `count`
                // accumulator is the same function MongoDB reports.
                Bson::Int32(1) | Bson::Int64(1) => ("count".to_string(), None),
                Bson::Double(v) if *v == 1.0 => ("count".to_string(), None),
                other => ("sum".to_string(), Some(lower_aggregate_expr(other)?)),
            },
            "$avg" => ("avg".to_string(), Some(lower_aggregate_expr(argument)?)),
            "$min" => ("min".to_string(), Some(lower_aggregate_expr(argument)?)),
            "$max" => ("max".to_string(), Some(lower_aggregate_expr(argument)?)),
            "$first" => ("first".to_string(), Some(lower_aggregate_expr(argument)?)),
            "$last" => ("last".to_string(), Some(lower_aggregate_expr(argument)?)),
            "$push" => {
                if let Bson::Document(options) = argument {
                    for modifier in ["$slice", "$position", "$sort"] {
                        if options.contains_key(modifier) {
                            return Err(refuse_operator(modifier));
                        }
                    }
                }
                ("push".to_string(), Some(lower_aggregate_expr(argument)?))
            }
            "$addToSet" => (
                "add_to_set".to_string(),
                Some(lower_aggregate_expr(argument)?),
            ),
            other => return Err(refuse_operator(other)),
        };
        let index = aggregates.len();
        aggregates.push(AggregateCall {
            function,
            args: argument_expr.into_iter().collect(),
            distinct: false,
            alias: None,
            limit: None,
            output_state: false,
        });
        outputs.push(Projection {
            expr: Expr::AggregateRef(index as u16),
            alias: Some(field.clone()),
        });
    }
    Ok(RelationalNode::Aggregate(AggregateNode {
        input: Box::new(input),
        group_by,
        aggregates,
        outputs,
        having: None,
        sets: GroupSets::None,
        with_totals: false,
        distinct: false,
    }))
}

fn lower_unwind(input: RelationalNode, argument: &Bson) -> Result<RelationalNode, MongoError> {
    let path = match argument {
        Bson::String(path) => path.clone(),
        Bson::Document(options) => {
            for key in options.keys() {
                if key != "path" {
                    return Err(refuse_operator(key));
                }
            }
            options
                .get_str("path")
                .map_err(|_| refuse_operator("$unwind"))?
                .to_string()
        }
        _ => return Err(refuse_operator("$unwind")),
    };
    let Some(field) = path.strip_prefix('$') else {
        return Err(refuse_operator("$unwind"));
    };
    Ok(RelationalNode::ArrayJoin(ArrayJoinNode {
        input: Box::new(input),
        left: false,
        items: vec![ArrayJoinItem {
            expr: column(field),
            element_domain: ValueDomain::Jsonb,
            target: None,
            alias: None,
            alias_name: Some(field.to_string()),
        }],
    }))
}

fn lower_lookup(
    input: RelationalNode,
    argument: &Bson,
    database: &str,
    catalog: &SharedCatalog,
    settings: &mut BTreeMap<String, String>,
    lookups: &mut usize,
) -> Result<RelationalNode, MongoError> {
    let document = argument
        .as_document()
        .ok_or_else(|| refuse_operator("$lookup"))?;
    for key in document.keys() {
        if !matches!(key.as_str(), "from" | "localField" | "foreignField" | "as") {
            return Err(refuse_operator("$lookup"));
        }
    }
    let from = document
        .get_str("from")
        .map_err(|_| refuse_operator("$lookup"))?;
    let local = document
        .get_str("localField")
        .map_err(|_| refuse_operator("$lookup"))?;
    let foreign = document
        .get_str("foreignField")
        .map_err(|_| refuse_operator("$lookup"))?;
    let as_field = document
        .get_str("as")
        .map_err(|_| refuse_operator("$lookup"))?;
    if from.contains('.') || as_field.is_empty() {
        return Err(refuse_operator("$lookup"));
    }
    // Same database, `document_store` only, before any row is read
    // (FR-MDB-072).
    let is_document_store = {
        let cat = catalog.read().unwrap_or_else(|e| e.into_inner());
        cat.describe(database, from)
            .map(|container| container.model == L3Model::DocumentStore)
            .unwrap_or(false)
    };
    if !is_document_store {
        return Err(refuse_operator("$lookup"));
    }
    let right = RelationalNode::Scan(ScanNode {
        source: TableSource::User {
            database: database.to_string(),
            table: from.to_string(),
        },
        projection: Vec::new(),
        alias: Some(as_field.to_string()),
        final_state: false,
        predicates: Vec::new(),
        sample: None,
    });
    let join = RelationalNode::Join(JoinNode {
        left: Box::new(input),
        right: Box::new(right),
        kind: spacestorage_query::request::JoinKind::Inner,
        on: vec![
            (ColumnRef {
                relation: None,
                name: local.to_string(),
                ordinal: 0,
            }, ColumnRef {
                relation: None,
                name: foreign.to_string(),
                ordinal: 0,
            }),
        ],
        global: false,
        residual: None,
        asof: None,
    });
    settings.insert(format!("mdb.lookup.{}.as", *lookups), as_field.to_string());
    *lookups += 1;
    Ok(join)
}

/// Build the lowered plan for one `find`.
///
/// Node order is `Project(Limit(Sort(Filter(Scan))))`, matching MongoDB's
/// filter → sort → skip/limit evaluation order. The Project node carries an
/// empty item list with `mdb.projection.exclude` when the projection is an
/// exclusion.
#[allow(clippy::too_many_arguments)]
pub fn find_plan(
    namespace: &str,
    collection: &str,
    filter: &Document,
    sort: Option<&Document>,
    skip: Option<i64>,
    limit: Option<i64>,
    projection: Option<&Document>,
) -> Result<RelationalPlan, MongoError> {
    let mut settings = BTreeMap::new();
    let scan = RelationalNode::Scan(ScanNode {
        source: TableSource::User {
            database: namespace.to_string(),
            table: collection.to_string(),
        },
        projection: Vec::new(),
        alias: None,
        final_state: false,
        // Equality predicates are the index-prefix contract with the scan
        // (T067); the full filter stays in the `Filter` node below.
        predicates: equality_predicates(filter),
        sample: None,
    });
    let mut root = if filter.is_empty() {
        scan
    } else {
        RelationalNode::Filter(FilterNode {
            input: Box::new(scan),
            predicate: lower_filter(filter)?,
        })
    };
    if let Some(sort) = sort {
        let keys = lower_sort(sort)?;
        if !keys.is_empty() {
            root = RelationalNode::Sort(SortNode {
                input: Box::new(root),
                keys,
                limit: None,
                offset: 0,
                with_ties: false,
            });
        }
    }
    let skip = skip.unwrap_or(0).max(0) as u64;
    let limit = limit.unwrap_or(0);
    if skip > 0 || limit > 0 {
        root = RelationalNode::Limit(LimitNode {
            input: Box::new(root),
            limit: if limit > 0 { limit as u64 } else { u64::MAX },
            offset: skip,
        });
    }
    if let Some(projection) = projection {
        if !projection.is_empty() {
            let items = lower_projection(projection, &mut settings)?;
            root = RelationalNode::Project(ProjectNode {
                input: Box::new(root),
                items,
            });
        }
    }
    Ok(RelationalPlan {
        ir_version: IR_VERSION,
        namespace: namespace.to_string(),
        database: Some(namespace.to_string()),
        table: collection.to_string(),
        root,
        read_consistency: ReadConsistency::Local,
        settings,
    })
}

fn lower_sort(sort: &Document) -> Result<Vec<SortKey>, MongoError> {
    let mut keys = Vec::new();
    for (field, direction) in sort {
        let descending = match direction {
            Bson::Int32(1) | Bson::Int64(1) => false,
            Bson::Int32(-1) | Bson::Int64(-1) => true,
            Bson::Double(v) if *v == 1.0 => false,
            Bson::Double(v) if *v == -1.0 => true,
            _ => return Err(MongoError::not_supported("sort")),
        };
        keys.push(SortKey {
            expr: column(field),
            descending,
        });
    }
    Ok(keys)
}

fn lower_projection(
    projection: &Document,
    settings: &mut BTreeMap<String, String>,
) -> Result<Vec<Projection>, MongoError> {
    let mut include = Vec::new();
    let mut exclude = Vec::new();
    for (field, flag) in projection {
        match flag {
            Bson::Int32(1) | Bson::Int64(1) | Bson::Boolean(true) => include.push(field.clone()),
            Bson::Int32(0) | Bson::Int64(0) | Bson::Boolean(false) => exclude.push(field.clone()),
            Bson::Double(value) if *value == 1.0 => include.push(field.clone()),
            Bson::Double(value) if *value == 0.0 => exclude.push(field.clone()),
            _ => return Err(refuse_operator("projection")),
        }
    }
    // `_id` may be excluded from an inclusion projection; any other mix is an
    // error naming `projection`.
    let only_id_excluded = exclude.iter().all(|field| field == "_id");
    if !include.is_empty() && !exclude.is_empty() && !only_id_excluded {
        return Err(refuse_operator("projection"));
    }
    if !include.is_empty() {
        if !exclude.iter().any(|field| field == "_id") && !include.iter().any(|f| f == "_id") {
            include.insert(0, "_id".to_string());
        }
        return Ok(include
            .into_iter()
            .map(|field| Projection {
                expr: column(&field),
                alias: None,
            })
            .collect());
    }
    settings.insert("mdb.projection.exclude".into(), exclude.join(","));
    Ok(Vec::new())
}

/// Lower a `find`'s `_id`-only equality filter to a key lookup.
pub fn id_equality(filter: &Document) -> Option<&Bson> {
    if filter.len() != 1 {
        return None;
    }
    let value = filter.get("_id")?;
    match value {
        Bson::Document(doc) if doc.keys().any(|key| key.starts_with('$')) => doc
            .get("$eq")
            .or_else(|| doc.get("$in").and_then(single_in)),
        other => Some(other),
    }
}

fn single_in(value: &Bson) -> Option<&Bson> {
    let Bson::Array(items) = value else {
        return None;
    };
    if items.len() == 1 {
        items.first()
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    #[test]
    fn closed_stage_names_are_exact() {
        assert!(is_closed_stage("$match"));
        assert!(!is_closed_stage("$facet"));
        assert!(!is_closed_stage("match"));
    }

    #[test]
    fn mdb_call_names_are_closed() {
        assert!(is_mdb_call("mdb_elem_match"));
        assert!(!is_mdb_call("mdb_nested"));
    }

    #[test]
    fn unlisted_operators_refuse_by_name() {
        let err = lower_filter(&doc! { "$expr": { "$eq": ["$a", 1] } }).unwrap_err();
        assert_eq!(err.code, LOCATION_40324);
        assert!(err.errmsg.contains("$expr"));
    }

    #[test]
    fn dotted_paths_and_logical_groups_lower() {
        let expr = lower_filter(&doc! {
            "$or": [ {"a.b": {"$gt": 1}}, {"c": {"$in": [1, 2]}} ],
            "d": {"$exists": true},
        })
        .unwrap();
        assert!(matches!(expr, Expr::Binary { op: BinaryOp::And, .. }));
    }

    #[test]
    fn projection_rules_follow_the_contract() {
        let mut settings = BTreeMap::new();
        let items = lower_projection(&doc! {"a": 1, "_id": 0}, &mut settings).unwrap();
        assert_eq!(items.len(), 1);
        let items = lower_projection(&doc! {"a": 0}, &mut settings).unwrap();
        assert!(items.is_empty());
        assert_eq!(settings.get("mdb.projection.exclude").unwrap(), "a");
        assert!(lower_projection(&doc! {"a": 1, "b": 0}, &mut settings).is_err());
    }

    #[test]
    fn sort_direction_is_closed() {
        assert!(lower_sort(&doc! {"a": 1, "b": -1}).is_ok());
        assert!(lower_sort(&doc! {"a": 2}).is_err());
    }
}
