//! Relational optimizer rules in one place (`T153`, `FR-CH-029/031/113`–`116`).
//!
//! Every rule is a pure rewrite over [`RelationalPlan`]; storage metadata is
//! supplied as [`ScanStat`] values so the optimizer never touches the catalog.
//! Partition / primary-key / granule pruning is not a separate rewrite: once a
//! predicate reaches `ScanNode.predicates`, [`spacestorage_query::columnar_ir::analyze`]
//! derives the prune from those same predicates, so the pushed form is the one
//! input to all of pruning.
//!
//! A rule that cannot be proven safe (an outer join, an anonymous width, a
//! non-cross reorder) is skipped rather than guessed.

use std::collections::{BTreeMap, BTreeSet};

use crate::columnar_ir::TableSource;
use crate::request::JoinKind;

use crate::relational::{
    AggregateNode, BinaryOp, ColumnRef, Expr, FilterNode, JoinNode, LimitNode, LiteralValue,
    ProjectNode, Projection, RelationalNode, RelationalPlan, SampleSpec, SetOpNode, SortKey,
    SortNode, UnaryOp,
};

/// The real row count of one scanned source, from the pinned manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanStat {
    pub source: TableSource,
    pub rows: u64,
    /// The source descriptor's column count; a scan whose projection is empty
    /// reads every column, so the width is needed to remap join positions.
    pub width: u16,
}

/// A rule that changed the plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    ConstantFolding,
    PredicatePushdown,
    ProjectionPruning,
    LimitPushdown,
    RedundantSort,
    JoinReorder,
}

impl Rule {
    pub fn name(self) -> &'static str {
        match self {
            Self::ConstantFolding => "constant-folding",
            Self::PredicatePushdown => "predicate-pushdown",
            Self::ProjectionPruning => "projection-pruning",
            Self::LimitPushdown => "limit-pushdown",
            Self::RedundantSort => "redundant-sort-elimination",
            Self::JoinReorder => "join-reorder",
        }
    }
}

/// Which rules fired, in the order they were applied.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OptimizationReport {
    pub applied: Vec<Rule>,
}

impl OptimizationReport {
    fn note(&mut self, rule: Rule) {
        if !self.applied.contains(&rule) {
            self.applied.push(rule);
        }
    }

    pub fn contains(&self, rule: Rule) -> bool {
        self.applied.contains(&rule)
    }
}

/// Apply every safe rule. `settings` carries the statement settings; the
/// cost-based join reorder is disabled by `spacestorage_optimize_join_order=0`.
pub fn optimize(
    plan: &mut RelationalPlan,
    stats: &[ScanStat],
    settings: &BTreeMap<String, String>,
) -> OptimizationReport {
    let mut report = OptimizationReport::default();

    if fold_constants(&mut plan.root) {
        report.note(Rule::ConstantFolding);
    }
    if push_predicates(&mut plan.root, stats) {
        report.note(Rule::PredicatePushdown);
    }
    if fold_constants(&mut plan.root) {
        report.note(Rule::ConstantFolding);
    }
    if push_limits(&mut plan.root) {
        report.note(Rule::LimitPushdown);
    }
    if remove_redundant_sorts(&mut plan.root) {
        report.note(Rule::RedundantSort);
    }
    let reorder_enabled = settings
        .get("spacestorage_optimize_join_order")
        .map(|value| value != "0" && !value.eq_ignore_ascii_case("off"))
        .unwrap_or(true);
    if reorder_enabled && reorder_joins(&mut plan.root, stats) {
        report.note(Rule::JoinReorder);
    }
    if prune_projection(&mut plan.root) {
        report.note(Rule::ProjectionPruning);
    }
    report
}

// -- constant folding -------------------------------------------------------

fn fold_constants(node: &mut RelationalNode) -> bool {
    let mut changed = false;
    match node {
        RelationalNode::Scan(scan) => {
            for predicate in &mut scan.predicates {
                changed |= fold_expr(predicate);
            }
        }
        RelationalNode::Values(values) => {
            for row in &mut values.rows {
                for expr in row {
                    changed |= fold_expr(expr);
                }
            }
        }
        RelationalNode::Filter(filter) => {
            changed |= fold_expr(&mut filter.predicate);
            changed |= fold_constants(&mut filter.input);
        }
        RelationalNode::Project(project) => {
            for item in &mut project.items {
                changed |= fold_expr(&mut item.expr);
            }
            changed |= fold_constants(&mut project.input);
        }
        RelationalNode::Sort(sort) => {
            for key in &mut sort.keys {
                changed |= fold_expr(&mut key.expr);
            }
            changed |= fold_constants(&mut sort.input);
        }
        RelationalNode::Limit(limit) => changed |= fold_constants(&mut limit.input),
        RelationalNode::Insert(insert) => changed |= fold_constants(&mut insert.input),
        RelationalNode::Explain(explain) => changed |= fold_constants(&mut explain.input),
        RelationalNode::Join(join) => {
            changed |= fold_constants(&mut join.left);
            changed |= fold_constants(&mut join.right);
            if let Some(residual) = &mut join.residual {
                changed |= fold_expr(residual);
            }
        }
        RelationalNode::Aggregate(aggregate) => {
            for expr in &mut aggregate.group_by {
                changed |= fold_expr(expr);
            }
            for call in &mut aggregate.aggregates {
                for arg in &mut call.args {
                    changed |= fold_expr(arg);
                }
            }
            for output in &mut aggregate.outputs {
                changed |= fold_expr(&mut output.expr);
            }
            if let Some(having) = &mut aggregate.having {
                changed |= fold_expr(having);
            }
            changed |= fold_constants(&mut aggregate.input);
        }
        RelationalNode::Window(window) => {
            for call in &mut window.calls {
                for arg in &mut call.args {
                    changed |= fold_expr(arg);
                }
                for key in &mut call.partition_by {
                    changed |= fold_expr(key);
                }
                for key in &mut call.order_by {
                    changed |= fold_expr(&mut key.expr);
                }
            }
            for output in &mut window.outputs {
                changed |= fold_expr(&mut output.expr);
            }
            changed |= fold_constants(&mut window.input);
        }
        RelationalNode::ArrayJoin(join) => {
            for item in &mut join.items {
                changed |= fold_expr(&mut item.expr);
            }
            changed |= fold_constants(&mut join.input);
        }
        RelationalNode::SetOp(setop) => {
            for input in &mut setop.inputs {
                changed |= fold_constants(input);
            }
        }
        RelationalNode::Ddl(_)
        | RelationalNode::Catalog(_)
        | RelationalNode::Distributed(_)
        | RelationalNode::TableFunction(_) => {}
    }
    changed
}

fn fold_expr(expr: &mut Expr) -> bool {
    let mut changed = false;
    match expr {
        Expr::Call { args, .. } => {
            for arg in args {
                changed |= fold_expr(arg);
            }
        }
        Expr::Unary { op, expr: inner } => {
            changed |= fold_expr(inner);
            if let Expr::Literal(value) = inner.as_ref() {
                match (op, value) {
                    (UnaryOp::Neg, LiteralValue::Int(value)) => {
                        if let Some(negated) = value.checked_neg() {
                            *expr = Expr::Literal(LiteralValue::Int(negated));
                            changed = true;
                        }
                    }
                    (UnaryOp::Neg, LiteralValue::Float(value)) => {
                        *expr = Expr::Literal(LiteralValue::Float(-value));
                        changed = true;
                    }
                    (UnaryOp::Not, LiteralValue::Bool(value)) => {
                        *expr = Expr::Literal(LiteralValue::Bool(!value));
                        changed = true;
                    }
                    (UnaryOp::Not, LiteralValue::UInt(value)) => {
                        *expr = Expr::Literal(LiteralValue::Bool(*value == 0));
                        changed = true;
                    }
                    _ => {}
                }
            }
        }
        Expr::Binary { op, left, right } => {
            changed |= fold_expr(left);
            changed |= fold_expr(right);            if let (Expr::Literal(left), Expr::Literal(right)) = (left.as_ref(), right.as_ref()) {
                if let Some(value) = fold_binary(*op, left, right) {
                    *expr = Expr::Literal(value);
                    changed = true;
                }
            }
        }
        Expr::Between {
            expr: inner,
            low,
            high,
            ..
        } => {
            changed |= fold_expr(inner);
            changed |= fold_expr(low);
            changed |= fold_expr(high);
        }
        Expr::InList { expr: inner, list, .. } => {
            changed |= fold_expr(inner);
            for item in list {
                changed |= fold_expr(item);
            }
        }
        Expr::Cast { expr: inner, .. } => {
            // Never fold an explicit cast into a bare literal: the cast's
            // declared domain is part of the result contract, and a literal
            // such as `UInt(300)` would narrow `UInt16` back to `Uint64`.
            // Execution applies the cast with the wire's `69`/`36`/`53` codes.
            changed |= fold_expr(inner);
        }
        Expr::Column(_)
        | Expr::Literal(_)
        | Expr::GroupKey(_)
        | Expr::AggregateRef(_)
        | Expr::WindowRef(_)
        | Expr::ScalarSubquery(_)
        | Expr::Exists { .. } => {}
    }
    changed
}

fn fold_binary(op: BinaryOp, left: &LiteralValue, right: &LiteralValue) -> Option<LiteralValue> {
    use LiteralValue::{Bool, Float, Int, UInt};
    let numeric = |value: &LiteralValue| -> Option<f64> {
        match value {
            UInt(value) => Some(*value as f64),
            Int(value) => Some(*value as f64),
            Float(value) => Some(*value),
            _ => None,
        }
    };
    let truth = |value: &LiteralValue| -> Option<bool> {
        match value {
            Bool(value) => Some(*value),
            UInt(value) => Some(*value != 0),
            _ => None,
        }
    };
    match op {
        BinaryOp::And | BinaryOp::Or => {
            let left = truth(left)?;
            let right = truth(right)?;
            Some(Bool(match op {
                BinaryOp::And => left && right,
                BinaryOp::Or => left || right,
                _ => unreachable!(),
            }))
        }
        BinaryOp::Eq | BinaryOp::NotEq | BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq => {
            let ordering = comparative(left, right)?;
            Some(Bool(match op {
                BinaryOp::Eq => ordering.is_eq(),
                BinaryOp::NotEq => !ordering.is_eq(),
                BinaryOp::Lt => ordering.is_lt(),
                BinaryOp::LtEq => !ordering.is_gt(),
                BinaryOp::Gt => ordering.is_gt(),
                BinaryOp::GtEq => !ordering.is_lt(),
                _ => unreachable!(),
            }))
        }
        BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => {
            if matches!(left, Float(_)) || matches!(right, Float(_)) {
                let (left, right) = (numeric(left)?, numeric(right)?);
                return match op {
                    BinaryOp::Add => Some(Float(left + right)),
                    BinaryOp::Sub => Some(Float(left - right)),
                    BinaryOp::Mul => Some(Float(left * right)),
                    BinaryOp::Div if right != 0.0 => Some(Float(left / right)),
                    BinaryOp::Mod if right != 0.0 => Some(Float(left % right)),
                    _ => None,
                };
            }
            match (left, right) {
                (UInt(left), UInt(right)) => match op {
                    BinaryOp::Add => left.checked_add(*right).map(UInt),
                    BinaryOp::Sub => left.checked_sub(*right).map(UInt),
                    BinaryOp::Mul => left.checked_mul(*right).map(UInt),
                    BinaryOp::Div if *right != 0 => {
                        Some(Float(*left as f64 / *right as f64))
                    }
                    BinaryOp::Mod if *right != 0 => Some(UInt(left % right)),
                    _ => None,
                },
                (Int(left), Int(right)) => {
                    let value = match op {
                        BinaryOp::Add => left.checked_add(*right),
                        BinaryOp::Sub => left.checked_sub(*right),
                        BinaryOp::Mul => left.checked_mul(*right),
                        BinaryOp::Mod if *right != 0 => left.checked_rem(*right),
                        _ => None,
                    };
                    value.map(Int)
                }
                (UInt(left), Int(right)) => {
                    let left = i128::from(*left);
                    let right = i128::from(*right);
                    signed_fold(op, left, right)
                }
                (Int(left), UInt(right)) => {
                    signed_fold(op, i128::from(*left), i128::from(*right))
                }
                _ => None,
            }
        }
    }
}

fn signed_fold(op: BinaryOp, left: i128, right: i128) -> Option<LiteralValue> {
    let value = match op {
        BinaryOp::Add => left.checked_add(right),
        BinaryOp::Sub => left.checked_sub(right),
        BinaryOp::Mul => left.checked_mul(right),
        BinaryOp::Mod if right != 0 => left.checked_rem(right),
        BinaryOp::Div if right != 0 => {
            return Some(LiteralValue::Float(left as f64 / right as f64))
        }
        _ => None,
    }?;
    i64::try_from(value).ok().map(LiteralValue::Int)
}

fn comparative(left: &LiteralValue, right: &LiteralValue) -> Option<std::cmp::Ordering> {
    use LiteralValue::{Date, DateTime, FixedString, Float, Int, String, UInt};
    match (left, right) {
        (UInt(left), UInt(right)) => Some(left.cmp(right)),
        (Int(left), Int(right)) => Some(left.cmp(right)),
        (Float(left), Float(right)) => Some(left.total_cmp(right)),
        (String(left), String(right)) => Some(left.cmp(right)),
        (FixedString(left), FixedString(right)) => Some(left.cmp(right)),
        (Date(left), Date(right)) => Some(left.cmp(right)),
        (DateTime(left), DateTime(right)) => Some(left.cmp(right)),
        (UInt(left), Int(right)) => Some(i128::from(*left).cmp(&i128::from(*right))),
        (Int(left), UInt(right)) => Some(i128::from(*left).cmp(&i128::from(*right))),
        _ => None,
    }
}

// -- predicate pushdown -----------------------------------------------------

fn push_predicates(node: &mut RelationalNode, stats: &[ScanStat]) -> bool {
    let mut changed = false;
    match node {
        RelationalNode::Filter(filter) => {
            changed |= push_predicates(&mut filter.input, stats);
            // A filter directly over a scan moves into the scan.
            let predicate = filter.predicate.clone();
            if let RelationalNode::Scan(scan) = filter.input.as_mut() {
                let mut predicates = Vec::new();
                split_conjuncts(predicate, &mut predicates);
                // `T148`: an `EXISTS`/scalar-subquery conjunct is substituted by
                // `exec::resolve_subqueries`, which walks `Filter` nodes but not
                // `ScanNode::predicates`. Keep those in the filter; only the
                // subquery-free conjuncts are pushed into the scan.
                let (residual, pushable): (Vec<_>, Vec<_>) =
                    predicates.into_iter().partition(contains_subquery);
                if pushable.is_empty() {
                    return changed;
                }
                scan.predicates.extend(pushable);
                if residual.is_empty() {
                    *node = RelationalNode::Scan(scan.clone());
                } else {
                    let mut predicate = None;
                    for conjunct in residual {
                        predicate = Some(match predicate {
                            None => conjunct,
                            Some(previous) => Expr::Binary {
                                op: BinaryOp::And,
                                left: Box::new(previous),
                                right: Box::new(conjunct),
                            },
                        });
                    }
                    let predicate = predicate.expect("residual is non-empty");
                    *node = RelationalNode::Filter(FilterNode {
                        input: Box::new(RelationalNode::Scan(scan.clone())),
                        predicate,
                    });
                }
                return true;
            }
            // `FR-CH-113`: a conjunct that references exactly one input of a
            // join moves below the join when that input is the preserved side.
            // The join output is the left input followed by the right, so a
            // right-side conjunct is rebased by the left width. Only an inner
            // input that is a full-width `Scan` is a target; anything else keeps
            // the conjunct above rather than guessing an ordinal mapping.
            if let RelationalNode::Join(join) = filter.input.as_mut() {
                let Some(left_width) = scan_width(&join.left, stats) else {
                    return changed;
                };
                let push_left = scan_width(&join.left, stats).is_some()
                    && matches!(
                        join.kind,
                        JoinKind::Inner
                            | JoinKind::Cross
                            | JoinKind::Left
                            | JoinKind::LeftSemi
                            | JoinKind::LeftAnti
                            | JoinKind::Asof
                    );
                let push_right = scan_width(&join.right, stats).is_some()
                    && matches!(join.kind, JoinKind::Inner | JoinKind::Cross | JoinKind::Right);
                if !push_left && !push_right {
                    return changed;
                }
                let mut predicates = Vec::new();
                split_conjuncts(filter.predicate.clone(), &mut predicates);
                let mut residual = Vec::new();
                let mut left_predicates = Vec::new();
                let mut right_predicates = Vec::new();
                for conjunct in predicates {
                    if contains_subquery(&conjunct) {
                        residual.push(conjunct);
                        continue;
                    }
                    let mut columns = BTreeSet::new();
                    collect_expr_columns(&conjunct, &mut columns);
                    if columns.is_empty() {
                        // A constant keeps the same rows on an inner/preserved
                        // side; an outer null-extended side must not lose them.
                        if push_left {
                            left_predicates.push(conjunct);
                        } else if push_right {
                            right_predicates.push(conjunct);
                        } else {
                            residual.push(conjunct);
                        }
                    } else if columns.iter().all(|column| *column < left_width) {
                        if push_left {
                            left_predicates.push(conjunct);
                        } else {
                            residual.push(conjunct);
                        }
                    } else if columns.iter().all(|column| *column >= left_width) {
                        if push_right {
                            right_predicates.push(conjunct);
                        } else {
                            residual.push(conjunct);
                        }
                    } else {
                        residual.push(conjunct);
                    }
                }
                if left_predicates.is_empty() && right_predicates.is_empty() {
                    return changed;
                }
                if let RelationalNode::Scan(scan) = join.left.as_mut() {
                    scan.predicates.extend(left_predicates);
                }
                if let RelationalNode::Scan(scan) = join.right.as_mut() {
                    for mut conjunct in right_predicates {
                        rebase_columns(&mut conjunct, left_width);
                        scan.predicates.push(conjunct);
                    }
                }
                let joined = RelationalNode::Join(join.clone());
                if residual.is_empty() {
                    *node = joined;
                } else {
                    let mut predicate = None;
                    for conjunct in residual {
                        predicate = Some(match predicate {
                            None => conjunct,
                            Some(previous) => Expr::Binary {
                                op: BinaryOp::And,
                                left: Box::new(previous),
                                right: Box::new(conjunct),
                            },
                        });
                    }
                    *node = RelationalNode::Filter(FilterNode {
                        input: Box::new(joined),
                        predicate: predicate.expect("residual is non-empty"),
                    });
                }
                return true;
            }
            // Two adjacent filters merge; the lower one is already in place.
            // `Filter(Filter(x))` is not produced by lowering, but a test plan
            // may present it, so keep the rule total.
            if let RelationalNode::Filter(inner) = filter.input.as_mut() {
                let conjunction = Expr::Binary {
                    op: BinaryOp::And,
                    left: Box::new(inner.predicate.clone()),
                    right: Box::new(filter.predicate.clone()),
                };
                inner.predicate = conjunction;
                *node = RelationalNode::Filter(inner.clone());
                return true;
            }
        }
        RelationalNode::Project(project) => changed |= push_predicates(&mut project.input, stats),
        RelationalNode::Sort(sort) => changed |= push_predicates(&mut sort.input, stats),
        RelationalNode::Limit(limit) => changed |= push_predicates(&mut limit.input, stats),
        RelationalNode::Insert(insert) => changed |= push_predicates(&mut insert.input, stats),
        RelationalNode::Explain(explain) => changed |= push_predicates(&mut explain.input, stats),
        RelationalNode::Join(join) => {
            changed |= push_predicates(&mut join.left, stats);
            changed |= push_predicates(&mut join.right, stats);
        }
        RelationalNode::Aggregate(aggregate) => {
            changed |= push_predicates(&mut aggregate.input, stats)
        }
        RelationalNode::Window(window) => changed |= push_predicates(&mut window.input, stats),
        RelationalNode::ArrayJoin(join) => changed |= push_predicates(&mut join.input, stats),
        RelationalNode::SetOp(setop) => {
            for input in &mut setop.inputs {
                changed |= push_predicates(input, stats);
            }
        }
        RelationalNode::Scan(_)
        | RelationalNode::Values(_)
        | RelationalNode::Ddl(_)
        | RelationalNode::Catalog(_)
        | RelationalNode::Distributed(_)
        | RelationalNode::TableFunction(_) => {}
    }
    changed
}

fn split_conjuncts(expr: Expr, out: &mut Vec<Expr>) {
    match expr {
        Expr::Binary {
            op: BinaryOp::And,
            left,
            right,
        } => {
            split_conjuncts(*left, out);
            split_conjuncts(*right, out);
        }
        other => out.push(other),
    }
}

/// The output width of a join input when it is a full-width scan, or `None`
/// when the ordinal mapping would need a projection rewrite.
fn scan_width(node: &RelationalNode, stats: &[ScanStat]) -> Option<u16> {
    let RelationalNode::Scan(scan) = node else {
        return None;
    };
    if !scan.projection.is_empty() {
        return None;
    }
    stats
        .iter()
        .find(|stat| stat.source == scan.source)
        .map(|stat| stat.width)
        .filter(|width| *width > 0)
}

/// Rebase a join output ordinal onto the right input's own numbering.
fn rebase_columns(expr: &mut Expr, base: u16) {
    match expr {
        Expr::Column(column) => column.ordinal = column.ordinal.saturating_sub(base),
        Expr::Unary { expr, .. } => rebase_columns(expr, base),
        Expr::Cast { expr, .. } => rebase_columns(expr, base),
        Expr::Call { args, .. } => {
            for arg in args {
                rebase_columns(arg, base);
            }
        }
        Expr::Binary { left, right, .. } => {
            rebase_columns(left, base);
            rebase_columns(right, base);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            rebase_columns(expr, base);
            rebase_columns(low, base);
            rebase_columns(high, base);
        }
        Expr::InList { expr, list, .. } => {
            rebase_columns(expr, base);
            for item in list {
                rebase_columns(item, base);
            }
        }
        Expr::Literal(_)
        | Expr::GroupKey(_)
        | Expr::AggregateRef(_)
        | Expr::WindowRef(_)
        | Expr::ScalarSubquery(_)
        | Expr::Exists { .. } => {}
    }
}

/// Whether a predicate carries an uncorrelated subquery that the executor
/// substitutes later (`T148`). Such a conjunct must stay in a `Filter` node.
fn contains_subquery(expr: &Expr) -> bool {
    match expr {
        Expr::ScalarSubquery(_) | Expr::Exists { .. } => true,
        Expr::Unary { expr, .. } => contains_subquery(expr),
        Expr::Cast { expr, .. } => contains_subquery(expr),
        Expr::Call { args, .. } => args.iter().any(contains_subquery),
        Expr::Binary { left, right, .. } => {
            contains_subquery(left) || contains_subquery(right)
        }
        Expr::Between {
            expr, low, high, ..
        } => contains_subquery(expr) || contains_subquery(low) || contains_subquery(high),
        Expr::InList { expr, list, .. } => {
            contains_subquery(expr) || list.iter().any(contains_subquery)
        }
        Expr::Column(_)
        | Expr::Literal(_)
        | Expr::GroupKey(_)
        | Expr::AggregateRef(_)
        | Expr::WindowRef(_) => false,
    }
}

// -- limit pushdown / redundant sort ---------------------------------------

fn push_limits(node: &mut RelationalNode) -> bool {
    let mut changed = false;
    match node {
        RelationalNode::Limit(limit) => {
            changed |= push_limits(&mut limit.input);
            if let RelationalNode::Sort(sort) = limit.input.as_mut() {
                if sort.limit.is_none() && sort.offset == 0 {
                    sort.limit = Some(limit.limit);
                    sort.offset = limit.offset;
                    *node = RelationalNode::Sort(sort.clone());
                    return true;
                }
            }
            if let RelationalNode::Limit(inner) = limit.input.as_mut() {
                if inner.offset == 0 {
                    inner.limit = inner.limit.min(limit.limit);
                    inner.offset = limit.offset;
                    *node = RelationalNode::Limit(inner.clone());
                    return true;
                }
            }
        }
        RelationalNode::Project(project) => changed |= push_limits(&mut project.input),
        RelationalNode::Sort(sort) => changed |= push_limits(&mut sort.input),
        RelationalNode::Insert(insert) => changed |= push_limits(&mut insert.input),
        RelationalNode::Explain(explain) => changed |= push_limits(&mut explain.input),
        RelationalNode::Join(join) => {
            changed |= push_limits(&mut join.left);
            changed |= push_limits(&mut join.right);
        }
        RelationalNode::Aggregate(aggregate) => changed |= push_limits(&mut aggregate.input),
        RelationalNode::Window(window) => changed |= push_limits(&mut window.input),
        RelationalNode::ArrayJoin(join) => changed |= push_limits(&mut join.input),
        RelationalNode::SetOp(setop) => {
            for input in &mut setop.inputs {
                changed |= push_limits(input);
            }
        }
        RelationalNode::Scan(_)
        | RelationalNode::Values(_)
        | RelationalNode::Ddl(_)
        | RelationalNode::Catalog(_)
        | RelationalNode::Distributed(_)
        | RelationalNode::TableFunction(_)
        | RelationalNode::Filter(_) => {
            if let RelationalNode::Filter(filter) = node {
                changed |= push_limits(&mut filter.input);
            }
        }
    }
    changed
}

fn remove_redundant_sorts(node: &mut RelationalNode) -> bool {
    let mut changed = false;
    match node {
        RelationalNode::Sort(sort) => {
            changed |= remove_redundant_sorts(&mut sort.input);
            let outer_keys = sort.keys.clone();
            let outer_limit = sort.limit;
            let outer_offset = sort.offset;
            let outer_ties = sort.with_ties;
            if let RelationalNode::Sort(inner) = sort.input.as_mut() {
                if inner.keys == outer_keys {
                    if outer_limit.is_none() && outer_offset == 0 {
                        *node = RelationalNode::Sort(inner.clone());
                        return true;
                    }
                    inner.limit = match (inner.limit, outer_limit) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (None, Some(b)) => Some(b),
                        (a, None) => a,
                    };
                    inner.offset = outer_offset;
                    inner.with_ties = outer_with_ties(inner.with_ties, outer_ties);
                    *node = RelationalNode::Sort(inner.clone());
                    return true;
                }
            }
        }
        RelationalNode::Project(project) => {
            changed |= remove_redundant_sorts(&mut project.input)
        }
        RelationalNode::Limit(limit) => changed |= remove_redundant_sorts(&mut limit.input),
        RelationalNode::Insert(insert) => changed |= remove_redundant_sorts(&mut insert.input),
        RelationalNode::Explain(explain) => {
            changed |= remove_redundant_sorts(&mut explain.input)
        }
        RelationalNode::Join(join) => {
            changed |= remove_redundant_sorts(&mut join.left);
            changed |= remove_redundant_sorts(&mut join.right);
        }
        RelationalNode::Aggregate(aggregate) => {
            changed |= remove_redundant_sorts(&mut aggregate.input)
        }
        RelationalNode::Window(window) => {
            changed |= remove_redundant_sorts(&mut window.input)
        }
        RelationalNode::ArrayJoin(join) => {
            changed |= remove_redundant_sorts(&mut join.input)
        }
        RelationalNode::SetOp(setop) => {
            for input in &mut setop.inputs {
                changed |= remove_redundant_sorts(input);
            }
        }
        RelationalNode::Scan(_)
        | RelationalNode::Values(_)
        | RelationalNode::Ddl(_)
        | RelationalNode::Catalog(_)
        | RelationalNode::Distributed(_)
        | RelationalNode::TableFunction(_)
        | RelationalNode::Filter(_) => {
            if let RelationalNode::Filter(filter) = node {
                changed |= remove_redundant_sorts(&mut filter.input);
            }
        }
    }
    changed
}

fn outer_with_ties(left: bool, right: bool) -> bool {
    left || right
}

// -- join reorder (cost-based) ---------------------------------------------

fn reorder_joins(node: &mut RelationalNode, stats: &[ScanStat]) -> bool {
    let mut changed = false;
    match node {
        RelationalNode::Join(_) => {
            if let Some(rewritten) = try_reorder(node, stats) {
                *node = rewritten;
                changed = true;
            }
            if let RelationalNode::Join(join) = node {
                changed |= reorder_joins(&mut join.left, stats);
                changed |= reorder_joins(&mut join.right, stats);
            }
        }
        RelationalNode::Project(project) => changed |= reorder_joins(&mut project.input, stats),
        RelationalNode::Filter(filter) => changed |= reorder_joins(&mut filter.input, stats),
        RelationalNode::Sort(sort) => changed |= reorder_joins(&mut sort.input, stats),
        RelationalNode::Limit(limit) => changed |= reorder_joins(&mut limit.input, stats),
        RelationalNode::Insert(insert) => changed |= reorder_joins(&mut insert.input, stats),
        RelationalNode::Explain(explain) => changed |= reorder_joins(&mut explain.input, stats),
        RelationalNode::Aggregate(aggregate) => {
            changed |= reorder_joins(&mut aggregate.input, stats)
        }
        RelationalNode::Window(window) => changed |= reorder_joins(&mut window.input, stats),
        RelationalNode::ArrayJoin(join) => changed |= reorder_joins(&mut join.input, stats),
        RelationalNode::SetOp(setop) => {
            for input in &mut setop.inputs {
                changed |= reorder_joins(input, stats);
            }
        }
        RelationalNode::Scan(_)
        | RelationalNode::Values(_)
        | RelationalNode::Ddl(_)
        | RelationalNode::Catalog(_)
        | RelationalNode::Distributed(_)
        | RelationalNode::TableFunction(_) => {}
    }
    changed
}

/// Flatten a left-deep chain of `CROSS JOIN`s with no predicates, estimate each
/// leaf from its [`ScanStat`], and rebuild the chain smallest-first. A final
/// `Project` restores the original output positions, so every parent expression
/// keeps its meaning.
fn try_reorder(node: &RelationalNode, stats: &[ScanStat]) -> Option<RelationalNode> {
    let mut leaves: Vec<(RelationalNode, u64, u16)> = Vec::new();
    let mut cursor = node;
    loop {
        match cursor {
            RelationalNode::Join(join) if is_safe_cross(join) => {
                let right = (*join.right).clone();
                let rows = estimate_rows(&right, stats)?;
                let width = estimate_width(&right, stats)?;
                leaves.push((right, rows, width));
                cursor = &join.left;
            }
            leaf => {
                let rows = estimate_rows(leaf, stats)?;
                let width = estimate_width(leaf, stats)?;
                leaves.push((leaf.clone(), rows, width));
                break;
            }
        }
    }
    if leaves.len() < 3 {
        return None;
    }
    leaves.reverse();
    let original: Vec<usize> = (0..leaves.len()).collect();
    let mut order = original.clone();
    order.sort_by_key(|index| (leaves[*index].1, *index));
    if order == original {
        return None;
    }

    // Absolute start position of every leaf in the original and reordered output.
    let mut original_start = Vec::with_capacity(leaves.len());
    let mut reordered_start = Vec::with_capacity(leaves.len());
    let mut position = 0u16;
    for (_, _, width) in &leaves {
        original_start.push(position);
        position = position.saturating_add(*width);
    }
    position = 0;
    for index in &order {
        reordered_start.push(position);
        position = position.saturating_add(leaves[*index].2);
    }
    let mut new_position = BTreeMap::new();
    for (rank, index) in order.iter().enumerate() {
        for offset in 0..leaves[*index].2 {
            new_position.insert(
                original_start[*index].saturating_add(offset),
                reordered_start[rank].saturating_add(offset),
            );
        }
    }
    let total = position;

    let mut rebuilt = leaves[order[0]].0.clone();
    for index in &order[1..] {
        rebuilt = RelationalNode::Join(JoinNode {
            left: Box::new(rebuilt),
            right: Box::new(leaves[*index].0.clone()),
            kind: JoinKind::Cross,
            on: Vec::new(),
            global: false,
            residual: None,
            asof: None,
        });
    }
    let items: Vec<Projection> = (0..total)
        .map(|original| Projection {
            expr: Expr::Column(ColumnRef {
                relation: None,
                name: String::new(),
                ordinal: new_position
                    .get(&original)
                    .copied()
                    .unwrap_or(original),
            }),
            alias: None,
        })
        .collect();
    Some(RelationalNode::Project(ProjectNode {
        input: Box::new(rebuilt),
        items,
    }))
}

fn is_safe_cross(join: &JoinNode) -> bool {
    join.kind == JoinKind::Cross
        && join.on.is_empty()
        && join.residual.is_none()
        && !join.global
        && join.asof.is_none()
}

fn estimate_rows(node: &RelationalNode, stats: &[ScanStat]) -> Option<u64> {
    match node {
        RelationalNode::Scan(scan) => Some(
            stats
                .iter()
                .find(|stat| stat.source == scan.source)
                .map(|stat| stat.rows)
                .unwrap_or(1),
        ),
        RelationalNode::Join(join) if is_safe_cross(join) => estimate_rows(&join.left, stats)?
            .checked_mul(estimate_rows(&join.right, stats)?)
            .or(Some(u64::MAX)),
        _ => Some(1),
    }
}

fn estimate_width(node: &RelationalNode, stats: &[ScanStat]) -> Option<u16> {
    match node {
        RelationalNode::Scan(scan) => {
            let width = stats
                .iter()
                .find(|stat| stat.source == scan.source)
                .map(|stat| stat.width)
                .unwrap_or_else(|| scan.projection.len() as u16);
            if width == 0 {
                None
            } else {
                Some(width)
            }
        }
        RelationalNode::Join(join) if is_safe_cross(join) => Some(
            estimate_width(&join.left, stats)?.saturating_add(estimate_width(&join.right, stats)?),
        ),
        RelationalNode::Project(project) => Some(project.items.len() as u16),
        _ => None,
    }
}

// -- projection pruning -----------------------------------------------------

fn prune_projection(node: &mut RelationalNode) -> bool {
    // `ARRAY JOIN` rewrites ordinals: the joined column keeps its position but
    // changes domain, and each alias appends a new ordinal that no scan owns.
    // Pushing the projected set into the scan would name those alias ordinals.
    if plan_has_array_join(node) {
        return false;
    }
    // Only a single-scan plan has one projection to narrow; a join keeps every
    // source column so concatenated positions stay stable.
    let mut scans = Vec::new();
    collect_scan_indices(node, &mut scans);
    if scans.len() != 1 {
        return false;
    }
    let mut used = BTreeSet::new();
    collect_used(node, &mut used, true);
    let RelationalNode::Scan(scan) = find_scan_mut(node).unwrap() else {
        return false;
    };
    if scan.final_state {
        // The table `ORDER BY` keys are not in the IR; keep the declared
        // projection so FINAL can always sort deterministically.
        return false;
    }
    if let Some(sample) = &scan.sample {
        used.insert(sample.column.ordinal);
    }
    for predicate in &scan.predicates {
        collect_expr_columns(predicate, &mut used);
    }
    if used.is_empty() {
        return false;
    }
    let projection: Vec<ColumnRef> = used
        .iter()
        .map(|ordinal| ColumnRef {
            relation: None,
            name: String::new(),
            ordinal: *ordinal,
        })
        .collect();
    if scan.projection == projection {
        return false;
    }
    scan.projection = projection;
    true
}

fn plan_has_array_join(node: &RelationalNode) -> bool {
    match node {
        RelationalNode::ArrayJoin(_) => true,
        RelationalNode::Scan(_)
        | RelationalNode::Values(_)
        | RelationalNode::Ddl(_)
        | RelationalNode::Catalog(_)
        | RelationalNode::Distributed(_)
        | RelationalNode::TableFunction(_) => false,
        RelationalNode::Filter(filter) => plan_has_array_join(&filter.input),
        RelationalNode::Project(project) => plan_has_array_join(&project.input),
        RelationalNode::Sort(sort) => plan_has_array_join(&sort.input),
        RelationalNode::Limit(limit) => plan_has_array_join(&limit.input),
        RelationalNode::Insert(insert) => plan_has_array_join(&insert.input),
        RelationalNode::Explain(explain) => plan_has_array_join(&explain.input),
        RelationalNode::Join(join) => {
            plan_has_array_join(&join.left) || plan_has_array_join(&join.right)
        }
        RelationalNode::Aggregate(aggregate) => plan_has_array_join(&aggregate.input),
        RelationalNode::Window(window) => plan_has_array_join(&window.input),
        RelationalNode::SetOp(setop) => setop.inputs.iter().any(plan_has_array_join),
    }
}

fn collect_scan_indices(node: &RelationalNode, out: &mut Vec<()>) {
    match node {
        RelationalNode::Scan(_) => out.push(()),
        RelationalNode::Filter(filter) => collect_scan_indices(&filter.input, out),
        RelationalNode::Project(project) => collect_scan_indices(&project.input, out),
        RelationalNode::Sort(sort) => collect_scan_indices(&sort.input, out),
        RelationalNode::Limit(limit) => collect_scan_indices(&limit.input, out),
        RelationalNode::Insert(insert) => collect_scan_indices(&insert.input, out),
        RelationalNode::Explain(explain) => collect_scan_indices(&explain.input, out),
        RelationalNode::Join(join) => {
            collect_scan_indices(&join.left, out);
            collect_scan_indices(&join.right, out);
        }
        RelationalNode::Aggregate(aggregate) => collect_scan_indices(&aggregate.input, out),
        RelationalNode::Window(window) => collect_scan_indices(&window.input, out),
        RelationalNode::ArrayJoin(join) => collect_scan_indices(&join.input, out),
        RelationalNode::SetOp(setop) => {
            for input in &setop.inputs {
                collect_scan_indices(input, out);
            }
        }
        RelationalNode::Values(_) | RelationalNode::Ddl(_)
        | RelationalNode::Catalog(_)
        | RelationalNode::Distributed(_)
        | RelationalNode::TableFunction(_) => {}
    }
}

fn find_scan_mut(node: &mut RelationalNode) -> Option<&mut RelationalNode> {
    match node {
        RelationalNode::Scan(_) => Some(node),
        RelationalNode::Filter(filter) => find_scan_mut(&mut filter.input),
        RelationalNode::Project(project) => find_scan_mut(&mut project.input),
        RelationalNode::Sort(sort) => find_scan_mut(&mut sort.input),
        RelationalNode::Limit(limit) => find_scan_mut(&mut limit.input),
        RelationalNode::Insert(insert) => find_scan_mut(&mut insert.input),
        RelationalNode::Explain(explain) => find_scan_mut(&mut explain.input),
        RelationalNode::Aggregate(aggregate) => find_scan_mut(&mut aggregate.input),
        RelationalNode::Window(window) => find_scan_mut(&mut window.input),
        RelationalNode::Join(join) => find_scan_mut(&mut join.left)
            .or_else(|| find_scan_mut(&mut join.right)),
        RelationalNode::ArrayJoin(join) => find_scan_mut(&mut join.input),
        RelationalNode::SetOp(setop) => setop
            .inputs
            .iter_mut()
            .find_map(|input| find_scan_mut(input)),
        RelationalNode::Values(_)
        | RelationalNode::Ddl(_)
        | RelationalNode::Catalog(_)
        | RelationalNode::Distributed(_)
        | RelationalNode::TableFunction(_) => None,
    }
}

/// Collect every column read above/below the scan. `Sort` keys over an output
/// projection are output positions, but the inner `Project` already names the
/// source columns, so unioning them is safe and never drops a read.
fn collect_used(node: &RelationalNode, out: &mut BTreeSet<u16>, _root: bool) {
    match node {
        RelationalNode::Scan(_) => {}
        RelationalNode::Values(values) => {
            for row in &values.rows {
                for expr in row {
                    collect_expr_columns(expr, out);
                }
            }
        }
        RelationalNode::Filter(filter) => {
            collect_expr_columns(&filter.predicate, out);
            collect_used(&filter.input, out, false);
        }
        RelationalNode::Project(project) => {
            for item in &project.items {
                collect_expr_columns(&item.expr, out);
            }
            collect_used(&project.input, out, false);
        }
        RelationalNode::Sort(sort) => collect_used(&sort.input, out, false),
        RelationalNode::Limit(limit) => collect_used(&limit.input, out, false),
        RelationalNode::Insert(insert) => collect_used(&insert.input, out, false),
        RelationalNode::Explain(explain) => collect_used(&explain.input, out, false),
        RelationalNode::Aggregate(aggregate) => {
            collect_aggregate_used(aggregate, out);
            collect_used(&aggregate.input, out, false);
        }
        RelationalNode::Window(window) => {
            for call in &window.calls {
                for arg in &call.args {
                    collect_expr_columns(arg, out);
                }
                for key in &call.partition_by {
                    collect_expr_columns(key, out);
                }
                for key in &call.order_by {
                    collect_expr_columns(&key.expr, out);
                }
            }
            for output in &window.outputs {
                collect_expr_columns(&output.expr, out);
            }
            collect_used(&window.input, out, false);
        }
        RelationalNode::ArrayJoin(join) => {
            for item in &join.items {
                collect_expr_columns(&item.expr, out);
            }
            collect_used(&join.input, out, false);
        }
        RelationalNode::Join(_) | RelationalNode::SetOp(_) => {}
        RelationalNode::Ddl(_)
        | RelationalNode::Catalog(_)
        | RelationalNode::Distributed(_)
        | RelationalNode::TableFunction(_) => {}
    }
}

fn collect_aggregate_used(aggregate: &AggregateNode, out: &mut BTreeSet<u16>) {
    for expr in &aggregate.group_by {
        collect_expr_columns(expr, out);
    }
    for call in &aggregate.aggregates {
        for expr in &call.args {
            collect_expr_columns(expr, out);
        }
    }
    if let Some(having) = &aggregate.having {
        collect_expr_columns(having, out);
    }
}

fn collect_expr_columns(expr: &Expr, out: &mut BTreeSet<u16>) {
    match expr {
        Expr::Column(column) => {
            out.insert(column.ordinal);
        }
        Expr::Unary { expr, .. } => collect_expr_columns(expr, out),
        Expr::Cast { expr, .. } => collect_expr_columns(expr, out),
        Expr::Call { args, .. } => {
            for arg in args {
                collect_expr_columns(arg, out);
            }
        }
        Expr::Binary { left, right, .. } => {
            collect_expr_columns(left, out);
            collect_expr_columns(right, out);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_expr_columns(expr, out);
            collect_expr_columns(low, out);
            collect_expr_columns(high, out);
        }
        Expr::InList { expr, list, .. } => {
            collect_expr_columns(expr, out);
            for item in list {
                collect_expr_columns(item, out);
            }
        }
        Expr::Literal(_)
        | Expr::GroupKey(_)
        | Expr::AggregateRef(_)
        | Expr::WindowRef(_)
        | Expr::ScalarSubquery(_)
        | Expr::Exists { .. } => {}
    }
}

// Keep the module's imports honest: `SampleSpec`, `SetOpNode`, `FilterNode`,
// `SortKey`, `SortNode`, `LimitNode` are part of the public signatures above in
// other crates; reference them so a refactor cannot leave a dead import.
#[allow(dead_code)]
fn _type_anchors(
    _: Option<SampleSpec>,
    _: Option<SetOpNode>,
    _: Option<FilterNode>,
    _: Option<SortKey>,
    _: Option<SortNode>,
    _: Option<LimitNode>,
) {
}
