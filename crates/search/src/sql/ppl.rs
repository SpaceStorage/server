//! PPL lowering onto the same plan as SQL and the DSL (`T176`; `FR-OS-1204`,
//! `FR-OS-1206`).
//!
//! PPL is a pipeline of stages. This build pins the stage order and set that
//! map onto one [`SqlQuery`] — and therefore onto one `SearchRequest`:
//!
//! ```text
//! source=<index>
//! [| where <filter>]
//! [| fields <field> [as <alias>] [, …] | | stats <agg> [as <alias>] [, …] [by <field> [, …]]]
//! [| sort [+|-]<field> [asc|desc] [, …]]
//! [| head [n]]
//! ```
//!
//! A stage outside that set (`eval`, `rename`, `dedup`, `top`, `rare`,
//! `parse`, `eventstats`, `join`, …) is refused by name with its position. A
//! stage in the wrong place (for example `sort` before `stats`, which would
//! change the meaning) is refused too: PPL orders stages, and silently moving
//! one would return different rows.

use crate::error::SearchError;

use super::parser::{
    parse_filter_text, AggFunc, Filter, OrderBy, OrderTarget, SelectItem, SqlQuery,
};

/// Parse a PPL pipeline into the statement SQL would write for it.
pub fn parse_ppl(source: &str) -> Result<SqlQuery, SearchError> {
    let stages = split_stages(source)?;
    let Some(first) = stages.first() else {
        return Err(syntax(0, "a PPL query must start with [source=<index>]"));
    };
    let (offset, text) = *first;
    let trimmed = text.trim_start();
    let lead = text.len() - trimmed.len();
    let Some(rest) = trimmed.strip_prefix("source") else {
        return Err(syntax(
            offset + lead,
            "a PPL query must start with [source=<index>]",
        ));
    };
    let rest = rest.trim_start();
    let Some(rest) = rest.strip_prefix('=') else {
        return Err(syntax(
            offset + lead + trimmed.len() - rest.len(),
            "expected [=] after [source]",
        ));
    };
    let index = rest.trim().to_string();
    if index.is_empty() {
        return Err(syntax(offset + lead, "[source] needs an index name"));
    }

    let mut filter: Option<Filter> = None;
    let mut select: Vec<SelectItem> = Vec::new();
    let mut group_by: Vec<String> = Vec::new();
    let mut stats_seen = false;
    let mut order_by: Vec<OrderBy> = Vec::new();
    let mut limit: Option<u64> = None;

    for (position, raw) in stages.iter().skip(1) {
        let stage = raw.trim();
        let stage_offset = position + raw.len() - raw.trim_start().len();
        if stage.is_empty() {
            return Err(syntax(*position, "an empty pipeline stage"));
        }
        let (command, argument) = split_command(stage);
        match command.to_ascii_lowercase().as_str() {
            "where" => {
                if filter.is_some() {
                    return Err(syntax(stage_offset, "a second [where] stage"));
                }
                let arg_offset = stage_offset + command.len();
                filter = Some(parse_filter_text(argument, arg_offset)?);
            }
            "fields" => {
                if stats_seen || !select.is_empty() {
                    return Err(syntax(
                        stage_offset,
                        "[fields] must appear once, before [stats]",
                    ));
                }
                select = parse_fields(argument, stage_offset + command.len())?;
            }
            "stats" => {
                if stats_seen || !select.is_empty() {
                    return Err(syntax(
                        stage_offset,
                        "[stats] must appear once, instead of [fields]",
                    ));
                }
                let (items, keys) = parse_stats(argument, stage_offset + command.len())?;
                select = items;
                group_by = keys;
                stats_seen = true;
            }
            "sort" => {
                if !order_by.is_empty() {
                    return Err(syntax(stage_offset, "a second [sort] stage"));
                }
                order_by = parse_sort(argument, stage_offset + command.len())?;
            }
            "head" => {
                if limit.is_some() {
                    return Err(syntax(stage_offset, "a second [head] stage"));
                }
                let argument = argument.trim();
                limit = Some(if argument.is_empty() {
                    10
                } else {
                    argument.parse::<u64>().map_err(|_| {
                        syntax(
                            stage_offset + command.len(),
                            format!("[head] needs a non-negative integer, got [{argument}]"),
                        )
                    })?
                });
            }
            other => {
                return Err(SearchError::SemanticCheck {
                    construct: format!("ppl command [{}]", other.to_ascii_lowercase()),
                    detail: format!(
                        "at position {stage_offset}: [{}] is not in the pinned PPL subset \
                         (source, where, fields, stats, sort, head)",
                        other.to_ascii_lowercase()
                    ),
                })
            }
        }
    }

    if select.is_empty() {
        select = vec![SelectItem::Star];
    }

    Ok(SqlQuery {
        select,
        index,
        filter,
        group_by,
        having: None,
        order_by,
        limit,
        offset: 0,
    })
}

fn syntax(position: usize, detail: impl Into<String>) -> SearchError {
    SearchError::SyntaxCheck {
        position,
        detail: detail.into(),
    }
}

/// Split on `|` outside string literals, keeping each stage's byte offset.
fn split_stages(source: &str) -> Result<Vec<(usize, &str)>, SearchError> {
    let bytes = source.as_bytes();
    let mut stages = Vec::new();
    let mut start = 0;
    let mut quoted: Option<u8> = None;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        match quoted {
            Some(quote) => {
                if byte == quote {
                    quoted = None;
                }
            }
            None => {
                if byte == b'\'' || byte == b'"' {
                    quoted = Some(byte);
                } else if byte == b'|' {
                    stages.push((start, &source[start..index]));
                    start = index + 1;
                }
            }
        }
        index += 1;
    }
    if quoted.is_some() {
        return Err(syntax(source.len(), "unterminated string literal"));
    }
    stages.push((start, &source[start..]));
    Ok(stages)
}

fn split_command(stage: &str) -> (&str, &str) {
    let command_end = stage
        .find(char::is_whitespace)
        .unwrap_or(stage.len());
    let command = &stage[..command_end];
    let argument = stage[command_end..].trim_start();
    (command, argument)
}

fn parse_fields(argument: &str, base: usize) -> Result<Vec<SelectItem>, SearchError> {
    let mut items = Vec::new();
    for part in split_top_level(argument, ',') {
        let text = part.trim();
        if text == "*" {
            items.push(SelectItem::Star);
            continue;
        }
        let (name, alias) = split_alias(text);
        let field = name.trim().to_string();
        if field.is_empty() {
            return Err(syntax(base, "[fields] names an empty column"));
        }
        let alias = alias
            .map(|alias| alias.trim().to_string())
            .unwrap_or_else(|| field.clone());
        items.push(SelectItem::Field { field, alias });
    }
    if items.is_empty() {
        return Err(syntax(base, "[fields] needs at least one field"));
    }
    Ok(items)
}

fn parse_stats(
    argument: &str,
    base: usize,
) -> Result<(Vec<SelectItem>, Vec<String>), SearchError> {
    let (aggregates, by) = match split_by(argument) {
        Some((left, right)) => (left, Some(right)),
        None => (argument, None),
    };
    let mut items = Vec::new();
    let mut aliases = std::collections::BTreeSet::new();
    for part in split_top_level(aggregates, ',') {
        let text = part.trim();
        if text.is_empty() {
            continue;
        }
        let (call, alias) = split_alias(text);
        let call = call.trim();
        let Some((name, inner)) = call.split_once('(') else {
            return Err(syntax(
                base,
                format!("[stats] expected an aggregate call, found [{call}]"),
            ));
        };
        let Some(inner) = inner.trim().strip_suffix(')') else {
            return Err(syntax(base, format!("[stats] [{call}] has no closing [)]")));
        };
        let func = match name.trim().to_ascii_lowercase().as_str() {
            "count" => AggFunc::Count,
            "sum" => AggFunc::Sum,
            "avg" => AggFunc::Avg,
            "min" => AggFunc::Min,
            "max" => AggFunc::Max,
            other => {
                return Err(SearchError::SemanticCheck {
                    construct: format!("ppl stats function [{other}]"),
                    detail: format!(
                        "at position {base}: only count|sum|avg|min|max are in the pinned PPL \
                         subset"
                    ),
                })
            }
        };
        let inner = inner.trim();
        let field = if inner.is_empty() || inner == "*" {
            if func != AggFunc::Count {
                return Err(SearchError::SemanticCheck {
                    construct: format!("ppl stats function [{}(*)]", func.name()),
                    detail: format!("at position {base}: only count accepts [*]"),
                });
            }
            None
        } else {
            Some(inner.to_string())
        };
        let alias = alias
            .map(|alias| alias.trim().to_string())
            .unwrap_or_else(|| match &field {
                Some(field) => format!("{}({field})", func.name()),
                None => "count()".to_string(),
            });
        if !aliases.insert(alias.clone()) {
            return Err(syntax(base, format!("[stats] repeats the column [{alias}]")));
        }
        items.push(SelectItem::Aggregate {
            func,
            field,
            alias,
        });
    }
    if items.is_empty() {
        return Err(syntax(base, "[stats] needs at least one aggregate"));
    }
    let mut group_by = Vec::new();
    if let Some(by) = by {
        for part in split_top_level(by, ',') {
            let key = part.trim();
            if key.is_empty() {
                continue;
            }
            group_by.push(key.to_string());
        }
        if group_by.is_empty() {
            return Err(syntax(base, "[stats] [by] needs at least one field"));
        }
    }
    // The `by` keys are projected before the aggregates, exactly as the SQL
    // statement `SELECT key, agg(…) … GROUP BY key` would name them; the
    // projection is what carries a group key into `datarows`.
    let mut select = Vec::with_capacity(items.len() + group_by.len());
    select.extend(group_by.iter().map(|key| SelectItem::Field {
        field: key.clone(),
        alias: key.clone(),
    }));
    select.extend(items);
    Ok((select, group_by))
}

fn parse_sort(argument: &str, base: usize) -> Result<Vec<OrderBy>, SearchError> {
    let mut order_by = Vec::new();
    for part in split_top_level(argument, ',') {
        let text = part.trim();
        if text.is_empty() {
            continue;
        }
        let position = base;
        let (desc, rest) = if let Some(rest) = text.strip_prefix('-') {
            (true, rest)
        } else if let Some(rest) = text.strip_prefix('+') {
            (false, rest)
        } else {
            (false, text)
        };
        let mut words = rest.split_whitespace();
        let Some(name) = words.next() else {
            return Err(syntax(position, "[sort] names an empty field"));
        };
        let desc = match words.next() {
            None => desc,
            Some(word) if word.eq_ignore_ascii_case("desc") => true,
            Some(word) if word.eq_ignore_ascii_case("asc") => false,
            Some(word) => {
                return Err(syntax(
                    position,
                    format!("[sort] direction [{word}] is not asc|desc"),
                ))
            }
        };
        order_by.push(OrderBy {
            target: OrderTarget::Field(name.to_string()),
            desc,
            position,
        });
    }
    if order_by.is_empty() {
        return Err(syntax(base, "[sort] needs at least one field"));
    }
    Ok(order_by)
}

/// Split at the first top-level ` by ` keyword (case-insensitive).
fn split_by(argument: &str) -> Option<(&str, &str)> {
    let bytes = argument.as_bytes();
    let mut depth = 0i32;
    let mut index = 0;
    while index + 4 <= bytes.len() {
        match bytes[index] {
            b'(' => depth += 1,
            b')' => depth -= 1,
            b' ' if depth == 0
                && bytes[index + 1].eq_ignore_ascii_case(&b'b')
                && bytes[index + 2].eq_ignore_ascii_case(&b'y')
                && bytes[index + 3] == b' ' =>
            {
                return Some((&argument[..index], argument[index + 4..].trim_start()));
            }
            _ => {}
        }
        index += 1;
    }
    None
}

fn split_top_level(argument: &str, delimiter: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut start = 0;
    for (index, byte) in argument.bytes().enumerate() {
        match byte {
            b'(' => depth += 1,
            b')' => depth -= 1,
            _ if byte == delimiter as u8 && depth == 0 => {
                parts.push(&argument[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    parts.push(&argument[start..]);
    parts
}

fn split_alias(text: &str) -> (&str, Option<&str>) {
    if let Some(index) = text.to_ascii_lowercase().find(" as ") {
        (&text[..index], Some(&text[index + 4..]))
    } else {
        (text, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::planner::{plan, request_to_dsl};

    #[test]
    fn a_ppl_pipeline_plans_the_same_request_as_sql() {
        let ppl = parse_ppl(
            "source=logs | where level = 'error' | fields level, bytes | sort -bytes | head 5",
        )
        .expect("parses");
        let sql = super::super::parser::parse_sql(
            "SELECT level, bytes FROM logs WHERE level = 'error' ORDER BY bytes DESC LIMIT 5",
        )
        .expect("parses");
        let ppl_plan = plan(&ppl, None).expect("plans");
        let sql_plan = plan(&sql, None).expect("plans");
        assert_eq!(request_to_dsl(&ppl_plan), request_to_dsl(&sql_plan));
    }

    #[test]
    fn an_unpinned_ppl_command_is_refused_with_its_position() {
        let error = parse_ppl("source=logs | top 3 host").expect_err("refused");
        assert_eq!(error.code(), "SemanticCheckException");
        assert!(error.to_string().contains("top"), "{error}");
        assert!(error.to_string().contains("position"), "{error}");
    }

    #[test]
    fn stats_by_lowers_onto_group_by() {
        let query = parse_ppl("source=logs | stats avg(bytes) as a by host | sort -a")
            .expect("parses");
        assert_eq!(query.group_by, vec!["host"]);
        assert_eq!(query.order_by.len(), 1);
        assert!(query.order_by[0].desc);
    }
}
