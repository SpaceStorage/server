//! Script compilation, `params` binding and the bounded evaluator
//! (`T172`; `FR-OS-1909`, `FR-OS-1721`).
//!
//! The parser ([`parser`]) owns the grammar; this module owns what a script may
//! see. A compiled [`Script`] is bound to exactly one [`ScriptContext`], so a
//! path published by another context is a parse-time refusal. Evaluation is
//! step-budgeted: there is no loop and no recursion the budget does not see.
//!
//! The language exposes no reflection, filesystem, network or process access,
//! because none of the whitelisted functions can reach one and the grammar has
//! no statement or definition form to build one.

pub mod parser;
pub mod store;

use std::collections::BTreeMap;

use serde_json::{Map, Value as Json};

use crate::error::SearchError;

pub use parser::{BinaryOp, Expr, Literal, UnaryOp, FUNCTIONS, MAX_NODES};

/// The most evaluations one script may perform per document
/// (`contracts/query-ast-v1.md` §5).
pub const MAX_EVALS: usize = 4096;

/// The context a script is compiled for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptContext {
    /// `query` context: `doc`, `_score`, `params`, `_now`.
    Score,
    /// `aggregation` context: `params` and bucket variables.
    Aggregation,
    /// `ingest` context: `ctx`, `params`.
    Ingest,
    /// `update` context: `ctx._source`, `params`, `doc`.
    Update,
}

impl ScriptContext {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Score => "query",
            Self::Aggregation => "aggregation",
            Self::Ingest => "ingest",
            Self::Update => "update",
        }
    }

    fn roots(self) -> &'static [&'static str] {
        match self {
            Self::Score => &["doc", "_score", "params", "_now"],
            Self::Aggregation => &["params"],
            Self::Ingest => &["ctx", "_source", "params"],
            Self::Update => &["ctx", "_source", "doc", "params"],
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "query" | "score" => Some(Self::Score),
            "aggregation" => Some(Self::Aggregation),
            "ingest" => Some(Self::Ingest),
            "update" => Some(Self::Update),
            _ => None,
        }
    }
}

/// A compiled, context-bound script.
#[derive(Debug, Clone)]
pub struct Script {
    source: String,
    context: ScriptContext,
    expr: Expr,
    nodes: usize,
}

impl Script {
    /// Compile `source` for `context`, refusing an unknown path or function.
    pub fn compile(source: &str, context: ScriptContext) -> Result<Self, SearchError> {
        let expr = parser::parse(source)?;
        validate(&expr, context)?;
        // `node_count` is cheap and the tree is already bounded.
        let nodes = node_count(&expr);
        Ok(Self {
            source: source.to_string(),
            context,
            expr,
            nodes,
        })
    }

    /// Compile the documented script body: a string or an object carrying
    /// `source` and an optional `lang` (`spacescript` or its documented
    /// `painless` alias).
    pub fn from_json(
        body: &Json,
        pointer: &str,
        context: ScriptContext,
    ) -> Result<Self, SearchError> {
        let (source, lang) = match body {
            Json::String(text) => (text.clone(), None),
            Json::Object(object) => {
                let source = match object.get("source").or_else(|| object.get("inline")) {
                    Some(Json::String(text)) => text.clone(),
                    Some(Json::Object(inner)) => inner
                        .get("source")
                        .and_then(Json::as_str)
                        .ok_or_else(|| SearchError::ScriptParse {
                            offset: 0,
                            construct: format!("{pointer}/source"),
                            detail: "a script object must carry a string [source]".into(),
                        })?
                        .to_string(),
                    _ => {
                        return Err(SearchError::ScriptParse {
                            offset: 0,
                            construct: format!("{pointer}/source"),
                            detail: "a script body must carry [source]".into(),
                        })
                    }
                };
                let lang = object
                    .get("lang")
                    .and_then(Json::as_str)
                    .map(str::to_string);
                (source, lang)
            }
            _ => {
                return Err(SearchError::ScriptParse {
                    offset: 0,
                    construct: pointer.to_string(),
                    detail: "a script body must be a string or an object".into(),
                })
            }
        };
        if let Some(lang) = lang {
            if lang != "spacescript" && lang != "painless" {
                return Err(SearchError::UnsupportedOperation {
                    clause: format!("script lang [{lang}]"),
                    detail: "this build executes only the bounded [spacescript] language \
                             (painless is accepted as an alias for the same grammar)"
                        .into(),
                });
            }
        }
        Self::compile(&source, context)
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    pub fn context(&self) -> ScriptContext {
        self.context
    }

    pub fn nodes(&self) -> usize {
        self.nodes
    }

    /// Evaluate against a scope. The step budget is enforced on every node.
    pub fn run(&self, scope: &ScriptScope<'_>) -> Result<Json, SearchError> {
        let mut state = EvalState {
            steps: 0,
            context: self.context,
        };
        eval(&self.expr, scope, &mut state)
    }
}

/// Everything a compiled script may read.
#[derive(Debug, Clone, Default)]
pub struct ScriptScope<'a> {
    pub ctx: Option<&'a Json>,
    pub params: Option<&'a Json>,
    pub doc: Option<&'a Json>,
    pub score: Option<f64>,
    pub now_millis: i64,
    pub variables: BTreeMap<String, Json>,
}

impl<'a> ScriptScope<'a> {
    pub fn ingest(ctx: &'a Json, params: &'a Json) -> Self {
        Self {
            ctx: Some(ctx),
            params: Some(params),
            ..Self::default()
        }
    }
}

struct EvalState {
    steps: usize,
    context: ScriptContext,
}

fn node_count(expr: &Expr) -> usize {
    expr.node_count()
}

fn validate(expr: &Expr, context: ScriptContext) -> Result<(), SearchError> {
    match expr {
        Expr::Literal(_) => Ok(()),
        Expr::Path(path) => {
            if path.is_empty() {
                return Err(SearchError::ScriptParse {
                    offset: 0,
                    construct: "path".into(),
                    detail: "an empty path is not publishable".into(),
                });
            }
            let root = path[0].as_str();
            if context.roots().contains(&root) {
                return Ok(());
            }
            // The aggregation context publishes bucket values by name; any
            // other root is refused, and a root published by another context is
            // named as such (contracts/query-ast-v1.md §5).
            if context == ScriptContext::Aggregation && !other_context_root(root) {
                return Ok(());
            }
            let owner = [
                ScriptContext::Score,
                ScriptContext::Aggregation,
                ScriptContext::Ingest,
                ScriptContext::Update,
            ]
            .into_iter()
            .find(|candidate| candidate.roots().contains(&root))
            .map(ScriptContext::as_str);
            let detail = match owner {
                Some(owner) => format!(
                    "path root [{root}] is published by the [{owner}] context, not by [{}]",
                    context.as_str()
                ),
                None => format!(
                    "path root [{root}] is not published by the [{}] context",
                    context.as_str()
                ),
            };
            Err(SearchError::ScriptParse {
                offset: 0,
                construct: root.to_string(),
                detail,
            })
        }
        Expr::Index(target, index) => {
            validate(target, context)?;
            validate(index, context)
        }
        Expr::Unary(_, inner) => validate(inner, context),
        Expr::Binary(_, left, right) => {
            validate(left, context)?;
            validate(right, context)
        }
        Expr::Ternary(condition, then, otherwise) => {
            validate(condition, context)?;
            validate(then, context)?;
            validate(otherwise, context)
        }
        Expr::Call { name, args } => {
            if !parser::is_function(name) {
                return Err(SearchError::ScriptParse {
                    offset: 0,
                    construct: name.clone(),
                    detail: format!(
                        "function [{name}] is not in the bounded whitelist; definitions and \
                         unlisted calls are not expressible"
                    ),
                });
            }
            for arg in args {
                validate(arg, context)?;
            }
            Ok(())
        }
        Expr::List(items) => {
            for item in items {
                validate(item, context)?;
            }
            Ok(())
        }
    }
}

fn other_context_root(root: &str) -> bool {
    [ScriptContext::Score, ScriptContext::Ingest, ScriptContext::Update]
        .into_iter()
        .any(|context| context.roots().contains(&root))
}

fn eval(expr: &Expr, scope: &ScriptScope<'_>, state: &mut EvalState) -> Result<Json, SearchError> {
    state.steps += 1;
    if state.steps > MAX_EVALS {
        return Err(SearchError::ScriptBudget {
            budget: "evaluation steps",
            limit: MAX_EVALS,
            observed: state.steps,
        });
    }
    match expr {
        Expr::Literal(literal) => Ok(parser::literal_json(literal)),
        Expr::Path(path) => resolve_path(path, scope),
        Expr::Index(target, index) => {
            let target = eval(target, scope, state)?;
            let index = eval(index, scope, state)?;
            Ok(match (&target, &index) {
                (Json::Array(items), Json::Number(number)) => number
                    .as_u64()
                    .and_then(|value| items.get(value as usize).cloned())
                    .unwrap_or(Json::Null),
                (Json::Object(map), Json::String(key)) => {
                    map.get(key).cloned().unwrap_or(Json::Null)
                }
                _ => Json::Null,
            })
        }
        Expr::Unary(op, inner) => {
            let value = eval(inner, scope, state)?;
            Ok(match op {
                UnaryOp::Not => Json::Bool(!truthy(&value)),
                UnaryOp::Negate => match number(&value) {
                    Some(value) => number_json(-value),
                    None => Json::Null,
                },
            })
        }
        Expr::Binary(op, left, right) => {
            // `&&`/`||`/`??` short-circuit, so budgets are not spent on the
            // branch that is not evaluated.
            if matches!(op, BinaryOp::And) {
                let left = eval(left, scope, state)?;
                if !truthy(&left) {
                    return Ok(Json::Bool(false));
                }
                return Ok(Json::Bool(truthy(&eval(right, scope, state)?)));
            }
            if matches!(op, BinaryOp::Or) {
                let left = eval(left, scope, state)?;
                if truthy(&left) {
                    return Ok(Json::Bool(true));
                }
                return Ok(Json::Bool(truthy(&eval(right, scope, state)?)));
            }
            if matches!(op, BinaryOp::Coalesce) {
                let left = eval(left, scope, state)?;
                if !left.is_null() {
                    return Ok(left);
                }
                return eval(right, scope, state);
            }
            let left = eval(left, scope, state)?;
            let right = eval(right, scope, state)?;
            Ok(binary(*op, &left, &right, state.context))
        }
        Expr::Ternary(condition, then, otherwise) => {
            if truthy(&eval(condition, scope, state)?) {
                eval(then, scope, state)
            } else {
                eval(otherwise, scope, state)
            }
        }
        Expr::Call { name, args } => {
            let mut values = Vec::with_capacity(args.len());
            for arg in args {
                values.push(eval(arg, scope, state)?);
            }
            call(name, &values)
        }
        Expr::List(items) => {
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                values.push(eval(item, scope, state)?);
            }
            Ok(Json::Array(values))
        }
    }
}

fn resolve_path(path: &[String], scope: &ScriptScope<'_>) -> Result<Json, SearchError> {
    let (root, rest) = path.split_first().expect("validated non-empty path");
    let mut value = match root.as_str() {
        "ctx" | "_source" => scope.ctx.cloned().unwrap_or(Json::Null),
        "params" => scope.params.cloned().unwrap_or(Json::Null),
        "doc" => scope.doc.cloned().unwrap_or(Json::Null),
        "_score" => scope
            .score
            .map(number_json)
            .unwrap_or(Json::Null),
        "_now" => Json::from(scope.now_millis),
        other => scope.variables.get(other).cloned().unwrap_or(Json::Null),
    };
    for segment in rest {
        value = match value {
            Json::Object(map) => map.get(segment).cloned().unwrap_or(Json::Null),
            Json::Array(items) => segment
                .parse::<usize>()
                .ok()
                .and_then(|index| items.get(index).cloned())
                .unwrap_or(Json::Null),
            _ => Json::Null,
        };
    }
    Ok(value)
}

fn binary(op: BinaryOp, left: &Json, right: &Json, _context: ScriptContext) -> Json {
    match op {
        BinaryOp::Eq => Json::Bool(equal(left, right)),
        BinaryOp::Ne => Json::Bool(!equal(left, right)),
        BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => {
            let ordering = compare(left, right);
            let flag = match op {
                BinaryOp::Lt => ordering < 0,
                BinaryOp::Le => ordering <= 0,
                BinaryOp::Gt => ordering > 0,
                BinaryOp::Ge => ordering >= 0,
                _ => unreachable!(),
            };
            Json::Bool(flag)
        }
        BinaryOp::Add => match (left, right) {
            (Json::String(left), Json::String(right)) => Json::String(format!("{left}{right}")),
            _ => match (number(left), number(right)) {
                (Some(left), Some(right)) => number_json(left + right),
                _ => Json::Null,
            },
        },
        BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Rem => {
            let (Some(left), Some(right)) = (number(left), number(right)) else {
                return Json::Null;
            };
            match op {
                BinaryOp::Sub => number_json(left - right),
                BinaryOp::Mul => number_json(left * right),
                BinaryOp::Div if right != 0.0 => number_json(left / right),
                BinaryOp::Rem if right != 0.0 => number_json(left % right),
                _ => Json::Null,
            }
        }
        BinaryOp::And | BinaryOp::Or | BinaryOp::Coalesce => Json::Bool(truthy(left)),
    }
}

fn equal(left: &Json, right: &Json) -> bool {
    if let (Some(left), Some(right)) = (number(left), number(right)) {
        return left == right;
    }
    left == right
}

fn compare(left: &Json, right: &Json) -> i8 {
    if let (Some(left), Some(right)) = (number(left), number(right)) {
        return match left.partial_cmp(&right) {
            Some(std::cmp::Ordering::Less) => -1,
            Some(std::cmp::Ordering::Greater) => 1,
            _ => 0,
        };
    }
    match (left, right) {
        (Json::String(left), Json::String(right)) => match left.cmp(right) {
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Greater => 1,
            std::cmp::Ordering::Equal => 0,
        },
        _ => 0,
    }
}

fn truthy(value: &Json) -> bool {
    match value {
        Json::Null => false,
        Json::Bool(flag) => *flag,
        Json::Number(number) => number.as_f64().unwrap_or(0.0) != 0.0,
        Json::String(text) => !text.is_empty(),
        Json::Array(items) => !items.is_empty(),
        Json::Object(map) => !map.is_empty(),
    }
}

fn number(value: &Json) -> Option<f64> {
    match value {
        Json::Number(number) => number.as_f64(),
        Json::Bool(flag) => Some(if *flag { 1.0 } else { 0.0 }),
        Json::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn number_json(value: f64) -> Json {
    if value.is_finite() && value.fract() == 0.0 && value.abs() <= i64::MAX as f64 {
        Json::from(value as i64)
    } else {
        serde_json::Number::from_f64(value)
            .map(Json::Number)
            .unwrap_or(Json::Null)
    }
}

fn text(value: &Json) -> Option<String> {
    match value {
        Json::String(text) => Some(text.clone()),
        Json::Number(number) => Some(number.to_string()),
        Json::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

fn call(name: &str, args: &[Json]) -> Result<Json, SearchError> {
    let arity = |expected: usize| -> Result<(), SearchError> {
        if args.len() >= expected {
            Ok(())
        } else {
            Err(SearchError::ScriptParse {
                offset: 0,
                construct: name.to_string(),
                detail: format!("function [{name}] takes at least {expected} argument(s)"),
            })
        }
    };
    match name {
        "abs" => {
            arity(1)?;
            let value = number(&args[0]).unwrap_or(0.0);
            Ok(number_json(value.abs()))
        }
        "ceil" | "floor" | "round" | "sqrt" | "log" | "exp" => {
            arity(1)?;
            let value = number(&args[0]).unwrap_or(0.0);
            Ok(number_json(match name {
                "ceil" => value.ceil(),
                "floor" => value.floor(),
                "round" => value.round(),
                "sqrt" => value.sqrt(),
                "log" => value.ln(),
                _ => value.exp(),
            }))
        }
        "pow" => {
            arity(2)?;
            let left = number(&args[0]).unwrap_or(0.0);
            let right = number(&args[1]).unwrap_or(0.0);
            Ok(number_json(left.powf(right)))
        }
        "min" | "max" => {
            arity(1)?;
            let values: Vec<f64> = args.iter().filter_map(number).collect();
            let result = if name == "min" {
                values.into_iter().fold(f64::INFINITY, f64::min)
            } else {
                values.into_iter().fold(f64::NEG_INFINITY, f64::max)
            };
            Ok(number_json(result))
        }
        "length" | "size" => {
            arity(1)?;
            let value = match &args[0] {
                Json::String(text) => text.chars().count(),
                Json::Array(items) => items.len(),
                Json::Object(map) => map.len(),
                _ => 0,
            };
            Ok(Json::from(value))
        }
        "substring" => {
            arity(2)?;
            let source: Vec<char> = text(&args[0]).unwrap_or_default().chars().collect();
            let start = number(&args[1]).unwrap_or(0.0) as isize;
            let start = start.clamp(0, source.len() as isize) as usize;
            let end = match args.get(2).and_then(number) {
                Some(length) => (start + length.max(0.0) as usize).min(source.len()),
                None => source.len(),
            };
            Ok(Json::String(source[start..end].iter().collect()))
        }
        "toLowerCase" => {
            arity(1)?;
            Ok(Json::String(
                text(&args[0]).unwrap_or_default().to_lowercase(),
            ))
        }
        "toUpperCase" => {
            arity(1)?;
            Ok(Json::String(
                text(&args[0]).unwrap_or_default().to_uppercase(),
            ))
        }
        "trim" => {
            arity(1)?;
            Ok(Json::String(
                text(&args[0]).unwrap_or_default().trim().to_string(),
            ))
        }
        "split" => {
            arity(2)?;
            let source = text(&args[0]).unwrap_or_default();
            let separator = text(&args[1]).unwrap_or_default();
            if separator.is_empty() {
                return Err(SearchError::ScriptParse {
                    offset: 0,
                    construct: "split".into(),
                    detail: "the separator must not be empty".into(),
                });
            }
            Ok(Json::Array(
                source
                    .split(separator.as_str())
                    .map(|part| Json::String(part.to_string()))
                    .collect(),
            ))
        }
        "join" => {
            arity(2)?;
            let separator = text(&args[1]).unwrap_or_default();
            let items = match &args[0] {
                Json::Array(items) => items.iter().filter_map(text).collect::<Vec<_>>(),
                other => vec![text(other).unwrap_or_default()],
            };
            Ok(Json::String(items.join(&separator)))
        }
        "replace" => {
            arity(3)?;
            let source = text(&args[0]).unwrap_or_default();
            let from = text(&args[1]).unwrap_or_default();
            let to = text(&args[2]).unwrap_or_default();
            Ok(Json::String(source.replace(&from, &to)))
        }
        "contains" => {
            arity(2)?;
            let source = text(&args[0]).unwrap_or_default();
            let needle = text(&args[1]).unwrap_or_default();
            Ok(Json::Bool(source.contains(&needle)))
        }
        "toEpochMilli" => {
            arity(1)?;
            match &args[0] {
                Json::Number(number) => Ok(Json::from(number.as_i64().unwrap_or(0))),
                Json::String(text) => Ok(text
                    .trim()
                    .parse::<i64>()
                    .map(Json::from)
                    .unwrap_or(Json::Null)),
                _ => Ok(Json::Null),
            }
        }
        // Whitelisted by the grammar but only meaningful with an engine that
        // binds vector/date data. Refuse by name instead of inventing a value.
        "knn_score" | "cosineSimilarity" | "dotProduct" | "l1norm" | "l2norm"
        | "dateFormat" => Err(SearchError::UnsupportedOperation {
            clause: format!("script function [{name}]"),
            detail: "this function needs engine-bound vector/date state that the current \
                     context does not publish"
                .into(),
        }),
        other => Err(SearchError::ScriptParse {
            offset: 0,
            construct: other.to_string(),
            detail: format!("function [{other}] is not in the bounded whitelist"),
        }),
    }
}

/// Parse a script context name (`query`, `aggregation`, `ingest`, `update`).
pub fn parse_context(text: &str) -> Option<ScriptContext> {
    ScriptContext::parse(text)
}

/// The whitelisted functions, for `GET /_scripts` and node info.
pub fn whitelisted_functions() -> &'static [&'static str] {
    FUNCTIONS
}

/// Helper for `ctx._source.path`-style object replacement (used by ingest).
pub fn apply_object_patch(target: &mut Json, patch: &Json) {
    match (target, patch) {
        (Json::Object(target), Json::Object(patch)) => {
            for (key, value) in patch {
                match target.get_mut(key) {
                    Some(existing) => apply_object_patch(existing, value),
                    None => {
                        target.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (slot, patch) => *slot = patch.clone(),
    }
}

/// Build a read-only `doc[field]` view for the score/update contexts.
pub fn doc_view(source: &Json) -> Json {
    let mut view = Map::new();
    if let Json::Object(map) = source {
        for (key, value) in map {
            let mut entry = Map::new();
            entry.insert("value".into(), value.clone());
            entry.insert(
                "values".into(),
                match value {
                    Json::Array(items) => Json::Array(items.clone()),
                    other => Json::Array(vec![other.clone()]),
                },
            );
            entry.insert(
                "size".into(),
                Json::from(match value {
                    Json::Array(items) => items.len(),
                    Json::Null => 0,
                    _ => 1,
                }),
            );
            entry.insert("empty".into(), Json::Bool(value.is_null()));
            view.insert(key.clone(), Json::Object(entry));
        }
    }
    Json::Object(view)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn params_bind_and_paths_resolve_in_the_ingest_context() {
        let script = Script::compile(
            "ctx.count > params.threshold ? toUpperCase(ctx.kind) : 'low'",
            ScriptContext::Ingest,
        )
        .expect("compiles");
        let source = json!({"count": 5, "kind": "book"});
        let params = json!({"threshold": 3});
        let scope = ScriptScope::ingest(&source, &params);
        assert_eq!(script.run(&scope).expect("runs"), json!("BOOK"));
    }

    #[test]
    fn a_path_from_another_context_is_refused_at_parse_time() {
        let error = Script::compile("doc['price'].value", ScriptContext::Ingest).expect_err("refused");
        assert_eq!(error.code(), "script_exception");
        assert!(error.to_string().contains("query"), "{error}");
    }

    #[test]
    fn an_unlisted_function_is_refused_by_name() {
        let error = Script::compile("exec('rm')", ScriptContext::Ingest).expect_err("refused");
        assert!(error.to_string().contains("exec"), "{error}");
        let error = Script::compile("ctx.system.exit(1)", ScriptContext::Ingest)
            .expect_err("method call");
        assert!(error.to_string().contains("call"), "{error}");
    }

    #[test]
    fn the_evaluation_budget_is_enforced() {
        let source = format!("{}1", "!".repeat(MAX_EVALS + 10));
        let script = Script::compile(&source, ScriptContext::Ingest).expect_err("node budget");
        assert_eq!(script.code(), "script_exception");
    }

    #[test]
    fn a_painless_alias_is_the_same_grammar_and_other_langs_are_named() {
        Script::from_json(
            &json!({"source": "ctx.a", "lang": "painless"}),
            "/script",
            ScriptContext::Ingest,
        )
        .expect("painless alias");
        let error = Script::from_json(
            &json!({"source": "ctx.a", "lang": "expression"}),
            "/script",
            ScriptContext::Ingest,
        )
        .expect_err("named refusal");
        assert!(error.to_string().contains("expression"), "{error}");
    }
}
