//! CQL abstract syntax tree.
//!
//! The AST is deliberately typed by *intent* rather than by wire shape: the
//! executor does all schema-aware coercion. Literals keep their source text so a
//! `text` and an `int` value can both be parsed unambiguously once the column
//! type is known.

use std::collections::BTreeMap;

/// A qualified object name (`keyspace.name`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableRef {
    pub keyspace: Option<String>,
    pub name: String,
}

impl TableRef {
    pub fn new(keyspace: Option<String>, name: impl Into<String>) -> Self {
        Self {
            keyspace,
            name: name.into(),
        }
    }

    pub fn qualified(&self) -> String {
        match &self.keyspace {
            Some(k) => format!("{k}.{}", self.name),
            None => self.name.clone(),
        }
    }
}

/// A value expression.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    /// A single-quoted string literal (already unescaped).
    Text(String),
    /// A bare token: number, uuid, date, boolean, identifier used as literal.
    Bare(String),
    Blob(Vec<u8>),
    Null,
    BindMarker { name: Option<String>, position: usize },
    List(Vec<Expr>),
    Set(Vec<Expr>),
    Map(Vec<(Expr, Expr)>),
    Tuple(Vec<Expr>),
    Udt(Vec<(String, Expr)>),
    /// `-x`, `+x`
    Unary { op: char, expr: Box<Expr> },
    /// `a + b` (counters) or arithmetic in WHERE (not supported at execution).
    Binary {
        op: BinOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Function { name: String, args: Vec<Expr> },
    /// `column` reference (only valid in `IF` conditions and LWT checks).
    Column(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
}

/// What a `SELECT` returns.
#[derive(Debug, Clone, PartialEq)]
pub enum SelectItem {
    All,
    Column(String),
    Aliased { expr: Expr, alias: String },
    /// `writetime(col)` / `ttl(col)`
    Writetime(String),
    Ttl(String),
    /// `count(*)`, `sum(x)`, `min(x)`, `max(x)`, `avg(x)`
    Aggregate { name: String, arg: Option<Expr> },
}

impl SelectItem {
    pub fn is_aggregate(&self) -> bool {
        matches!(self, Self::Aggregate { .. })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompareOp {    Eq,
    Ne,
    Lt,
    Lte,
    Gt,
    Gte,
    In,
    Contains,
    ContainsKey,
    Like,
}

impl CompareOp {
    pub fn symbol(self) -> &'static str {
        match self {
            Self::Eq => "=",
            Self::Ne => "!=",
            Self::Lt => "<",
            Self::Lte => "<=",
            Self::Gt => ">",
            Self::Gte => ">=",
            Self::In => "IN",
            Self::Contains => "CONTAINS",
            Self::ContainsKey => "CONTAINS KEY",
            Self::Like => "LIKE",
        }
    }
}

/// One `WHERE` restriction. Multiple restrictions are ANDed.
#[derive(Debug, Clone, PartialEq)]
pub struct Relation {
    pub column: String,
    pub op: CompareOp,
    pub value: Expr,
    /// `IN` values.
    pub values: Vec<Expr>,
    /// Token-range relation: `token(pk) > ?`.
    pub token: bool,
    /// `WHERE token(pk) >= ?` second bound for ranges.
    pub token_end: Option<(CompareOp, Expr)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SelectStatement {
    pub table: TableRef,
    pub items: Vec<SelectItem>,
    pub distinct: bool,
    pub json: bool,
    pub where_clause: Vec<Relation>,
    pub order_by: Vec<(String, bool)>, // (column, ascending)
    pub limit: Option<Expr>,
    pub per_partition_limit: Option<Expr>,
    pub allow_filtering: bool,
    pub group_by: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InsertStatement {
    pub table: TableRef,
    pub columns: Vec<String>,
    pub values: Vec<Expr>,
    pub if_not_exists: bool,
    pub ttl: Option<Expr>,
    pub timestamp: Option<Expr>,
    pub json: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Assignment {
    Set {
        column: String,
        value: Expr,
        /// Subscript for map/list/UDT cells (`m['k']`, `l[0]`, `u.f`).
        path: Vec<Expr>,
    },
    /// `SET c = c + 1` for counters.
    Add { column: String, value: Expr },
    /// `SET c = c - 1` for counters.
    Sub { column: String, value: Expr },
    /// `SET l = [x] + l` / `l = l + [x]` / `l = l - [x]`.
    ListPrepend { column: String, value: Expr },
    ListAppend { column: String, value: Expr },
    ListRemove { column: String, value: Expr },
}

#[derive(Debug, Clone, PartialEq)]
pub struct UpdateStatement {
    pub table: TableRef,
    pub assignments: Vec<Assignment>,
    pub where_clause: Vec<Relation>,
    pub conditions: Vec<Relation>,
    pub if_exists: bool,
    pub ttl: Option<Expr>,
    pub timestamp: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DeleteStatement {
    pub table: TableRef,
    pub columns: Vec<String>,
    pub where_clause: Vec<Relation>,
    pub conditions: Vec<Relation>,
    pub if_exists: bool,
    pub timestamp: Option<Expr>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchKind {
    Logged,
    Unlogged,
    Counter,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BatchStatement {
    Insert(InsertStatement),
    Update(UpdateStatement),
    Delete(DeleteStatement),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Batch {
    pub kind: BatchKind,
    pub statements: Vec<BatchStatement>,
    pub timestamp: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateKeyspace {
    pub name: String,
    pub if_not_exists: bool,
    pub replication: BTreeMap<String, String>,
    pub durable_writes: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AlterKeyspace {
    pub name: String,
    pub replication: Option<BTreeMap<String, String>>,
    pub durable_writes: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDefinition {
    pub name: String,
    pub ty: String,
    pub kind: ColumnKindAst,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnKindAst {
    Regular,
    Static,
    PrimaryKey,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateTable {
    pub table: TableRef,
    pub if_not_exists: bool,
    pub columns: Vec<ColumnDefinition>,
    pub partition_key: Vec<String>,
    pub clustering_key: Vec<String>,
    pub options: BTreeMap<String, String>,
    pub clustering_order: BTreeMap<String, bool>, // true = ASC
    pub compact_storage: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AlterTableOp {
    Add(Vec<ColumnDefinition>),
    Drop(Vec<String>),
    Rename(Vec<(String, String)>),
    With(BTreeMap<String, String>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct AlterTable {
    pub table: TableRef,
    pub op: AlterTableOp,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateIndex {
    pub name: Option<String>,
    pub table: TableRef,
    pub column: String,
    /// `KEYS(m)`, `VALUES(m)`, `ENTRIES(m)`, `FULL(m)`.
    pub target: IndexTarget,
    pub if_not_exists: bool,
    pub options: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexTarget {
    Column,
    Keys(String),
    Values(String),
    Entries(String),
    Full(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateType {
    pub keyspace: Option<String>,
    pub name: String,
    pub if_not_exists: bool,
    pub fields: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AlterType {
    pub keyspace: Option<String>,
    pub name: String,
    pub add: Vec<(String, String)>,
    pub rename: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateView {
    pub view: TableRef,
    pub base: TableRef,
    pub if_not_exists: bool,
    pub partition_key: Vec<String>,
    pub clustering_key: Vec<String>,
    pub columns: Vec<SelectItem>,
    pub where_clause: Vec<Relation>,
    pub options: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Grant {
    pub permission: String,
    pub resource: Resource,
    pub role: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Resource {
    AllKeyspaces,
    Keyspace(String),
    Table(TableRef),
    Role(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateRole {
    pub name: String,
    pub if_not_exists: bool,
    pub superuser: bool,
    pub login: bool,
    pub password: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ListRoles {
    pub role: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ListPermissions {
    pub permission: Option<String>,
    pub resource: Option<Resource>,
    pub role: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AlterRole {
    pub name: String,
    pub superuser: Option<bool>,
    pub login: Option<bool>,
    pub password: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    Select(SelectStatement),
    Insert(InsertStatement),
    Update(UpdateStatement),
    Delete(DeleteStatement),
    Batch(Batch),
    Use(String),
    CreateKeyspace(CreateKeyspace),
    AlterKeyspace(AlterKeyspace),
    DropKeyspace {
        name: String,
        if_exists: bool,
    },
    CreateTable(CreateTable),
    AlterTable(AlterTable),
    DropTable {
        table: TableRef,
        if_exists: bool,
    },
    Truncate {
        table: TableRef,
    },
    CreateIndex(CreateIndex),
    DropIndex {
        keyspace: Option<String>,
        name: String,
        if_exists: bool,
    },
    CreateType(CreateType),
    AlterType(AlterType),
    DropType {
        keyspace: Option<String>,
        name: String,
        if_exists: bool,
    },
    CreateView(CreateView),
    DropView {
        view: TableRef,
        if_exists: bool,
    },
    Grant(Grant),
    Revoke(Grant),
    CreateRole(CreateRole),
    AlterRole(AlterRole),
    DropRole {
        name: String,
        if_exists: bool,
    },
    ListRoles(ListRoles),
    ListPermissions(ListPermissions),
}

impl Statement {
    /// Whether the statement changes schema (used for SCHEMA_CHANGE events).
    pub fn is_schema_change(&self) -> bool {
        matches!(
            self,
            Statement::CreateKeyspace(_)
                | Statement::AlterKeyspace(_)
                | Statement::DropKeyspace { .. }
                | Statement::CreateTable(_)
                | Statement::AlterTable(_)
                | Statement::DropTable { .. }
                | Statement::Truncate { .. }
                | Statement::CreateIndex(_)
                | Statement::DropIndex { .. }
                | Statement::CreateType(_)
                | Statement::AlterType(_)
                | Statement::DropType { .. }
                | Statement::CreateView(_)
                | Statement::DropView { .. }
        )
    }

    /// Whether executing the statement writes data.
    pub fn is_mutation(&self) -> bool {
        matches!(
            self,
            Statement::Insert(_)
                | Statement::Update(_)
                | Statement::Delete(_)
                | Statement::Batch(_)
                | Statement::Truncate { .. }
        )
    }

    /// The table this statement targets, when it targets one.
    pub fn table(&self) -> Option<&TableRef> {
        match self {
            Statement::Select(s) => Some(&s.table),
            Statement::Insert(s) => Some(&s.table),
            Statement::Update(s) => Some(&s.table),
            Statement::Delete(s) => Some(&s.table),
            Statement::CreateTable(s) => Some(&s.table),
            Statement::AlterTable(s) => Some(&s.table),
            Statement::DropTable { table, .. } => Some(table),
            Statement::Truncate { table } => Some(table),
            Statement::CreateIndex(s) => Some(&s.table),
            Statement::CreateView(s) => Some(&s.base),
            Statement::DropView { view, .. } => Some(view),
            _ => None,
        }
    }
}

/// Maximum number of bind markers the protocol will accept per statement.
pub const MAX_BIND_MARKERS: usize = 65_535;

/// Collect bind markers in appearance order, so the executor can map values to
/// the same positions the parser assigned.
pub fn bind_markers(expr: &Expr, out: &mut Vec<(usize, Option<String>)>) {
    match expr {
        Expr::BindMarker { name, position } => out.push((*position, name.clone())),
        Expr::List(items) | Expr::Set(items) | Expr::Tuple(items) => {
            for item in items {
                bind_markers(item, out);
            }
        }
        Expr::Map(entries) => {
            for (k, v) in entries {
                bind_markers(k, out);
                bind_markers(v, out);
            }
        }
        Expr::Udt(fields) => {
            for (_, v) in fields {
                bind_markers(v, out);
            }
        }
        Expr::Unary { expr, .. } => bind_markers(expr, out),
        Expr::Binary { left, right, .. } => {
            bind_markers(left, out);
            bind_markers(right, out);
        }
        Expr::Function { args, .. } => {
            for a in args {
                bind_markers(a, out);
            }
        }
        Expr::Text(_) | Expr::Bare(_) | Expr::Blob(_) | Expr::Null | Expr::Column(_) => {}
    }
}

/// Add `offset` to every bind-marker position inside one expression.
///
/// Native `BATCH` frames concatenate the values of every contained statement
/// into a single value list, while the parser numbers markers per statement.
/// Shifting the markers of statement *n* by the number of values its
/// predecessors contributed maps both views onto each other.
pub fn shift_expr_markers(expr: &mut Expr, offset: usize) {
    match expr {
        Expr::BindMarker { position, .. } => *position += offset,
        Expr::List(items) | Expr::Set(items) | Expr::Tuple(items) => {
            for item in items {
                shift_expr_markers(item, offset);
            }
        }
        Expr::Map(entries) => {
            for (key, value) in entries {
                shift_expr_markers(key, offset);
                shift_expr_markers(value, offset);
            }
        }
        Expr::Udt(fields) => {
            for (_, value) in fields {
                shift_expr_markers(value, offset);
            }
        }
        Expr::Unary { expr, .. } => shift_expr_markers(expr, offset),
        Expr::Binary { left, right, .. } => {
            shift_expr_markers(left, offset);
            shift_expr_markers(right, offset);
        }
        Expr::Function { args, .. } => {
            for arg in args {
                shift_expr_markers(arg, offset);
            }
        }
        Expr::Text(_) | Expr::Bare(_) | Expr::Blob(_) | Expr::Null | Expr::Column(_) => {}
    }
}

fn shift_relation_markers(relation: &mut Relation, offset: usize) {
    shift_expr_markers(&mut relation.value, offset);
    for value in &mut relation.values {
        shift_expr_markers(value, offset);
    }
    if let Some((_, expr)) = &mut relation.token_end {
        shift_expr_markers(expr, offset);
    }
}

fn shift_insert_markers(insert: &mut InsertStatement, offset: usize) {
    for value in &mut insert.values {
        shift_expr_markers(value, offset);
    }
    if let Some(expr) = &mut insert.ttl {
        shift_expr_markers(expr, offset);
    }
    if let Some(expr) = &mut insert.timestamp {
        shift_expr_markers(expr, offset);
    }
    if let Some(expr) = &mut insert.json {
        shift_expr_markers(expr, offset);
    }
}

fn shift_update_markers(update: &mut UpdateStatement, offset: usize) {
    for assignment in &mut update.assignments {
        match assignment {
            Assignment::Set { value, path, .. } => {
                shift_expr_markers(value, offset);
                for expr in path {
                    shift_expr_markers(expr, offset);
                }
            }
            Assignment::Add { value, .. }
            | Assignment::Sub { value, .. }
            | Assignment::ListPrepend { value, .. }
            | Assignment::ListAppend { value, .. }
            | Assignment::ListRemove { value, .. } => shift_expr_markers(value, offset),
        }
    }
    for relation in update.where_clause.iter_mut().chain(update.conditions.iter_mut()) {
        shift_relation_markers(relation, offset);
    }
    if let Some(expr) = &mut update.ttl {
        shift_expr_markers(expr, offset);
    }
    if let Some(expr) = &mut update.timestamp {
        shift_expr_markers(expr, offset);
    }
}

fn shift_delete_markers(delete: &mut DeleteStatement, offset: usize) {
    for relation in delete.where_clause.iter_mut().chain(delete.conditions.iter_mut()) {
        shift_relation_markers(relation, offset);
    }
    if let Some(expr) = &mut delete.timestamp {
        shift_expr_markers(expr, offset);
    }
}

/// Add `offset` to every bind-marker position in a DML statement.
pub fn shift_statement_markers(statement: &mut Statement, offset: usize) {
    match statement {
        Statement::Select(select) => {
            for item in &mut select.items {
                match item {
                    SelectItem::Aggregate { arg: Some(expr), .. } => {
                        shift_expr_markers(expr, offset)
                    }
                    _ => {}
                }
            }
            for relation in &mut select.where_clause {
                shift_relation_markers(relation, offset);
            }
            if let Some(expr) = &mut select.limit {
                shift_expr_markers(expr, offset);
            }
            if let Some(expr) = &mut select.per_partition_limit {
                shift_expr_markers(expr, offset);
            }
        }
        Statement::Insert(insert) => shift_insert_markers(insert, offset),
        Statement::Update(update) => shift_update_markers(update, offset),
        Statement::Delete(delete) => shift_delete_markers(delete, offset),
        Statement::Batch(batch) => {
            for entry in &mut batch.statements {
                match entry {
                    BatchStatement::Insert(insert) => shift_insert_markers(insert, offset),
                    BatchStatement::Update(update) => shift_update_markers(update, offset),
                    BatchStatement::Delete(delete) => shift_delete_markers(delete, offset),
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bind_marker_positions_are_in_source_order() {
        let stmt = Statement::Insert(InsertStatement {
            table: TableRef::new(None, "t"),
            columns: vec!["a".into(), "b".into()],
            values: vec![
                Expr::BindMarker {
                    name: None,
                    position: 0,
                },
                Expr::BindMarker {
                    name: Some("b".into()),
                    position: 1,
                },
            ],
            if_not_exists: false,
            ttl: None,
            timestamp: None,
            json: None,
        });
        let Statement::Insert(insert) = stmt else {
            panic!()
        };
        let mut marks = Vec::new();
        for value in &insert.values {
            bind_markers(value, &mut marks);
        }
        assert_eq!(marks, vec![(0, None), (1, Some("b".into()))]);
    }
}
