//! Recursive-descent CQL parser.
//!
//! The grammar follows Cassandra 4.x CQL. Unsupported constructs fail with a
//! positioned error naming the construct instead of being accepted and ignored.

use std::collections::BTreeMap;

use crate::ast::*;
use crate::lexer::{lex, Token, TokenKind};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub message: String,
    pub position: usize,
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "line 1:{} {}", self.position + 1, self.message)
    }
}

impl std::error::Error for ParseError {}

type PResult<T> = Result<T, ParseError>;

pub fn parse(input: &str) -> PResult<Statement> {
    let tokens = lex(input).map_err(|e| ParseError {
        message: e.message,
        position: e.position,
    })?;
    let mut p = Parser::new(tokens);
    let stmt = p.parse_statement()?;
    p.eat_symbol(';');
    if !p.at_eof() {
        return Err(p.error("unexpected trailing input"));
    }
    Ok(stmt)
}

/// Parse a batch body (`BEGIN BATCH ... APPLY BATCH`).
pub fn parse_batch(input: &str) -> PResult<Batch> {
    match parse(input)? {
        Statement::Batch(b) => Ok(b),
        _ => Err(ParseError {
            message: "expected BATCH".into(),
            position: 0,
        }),
    }
}

pub struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    next_marker: usize,
}

impl Parser {
    pub fn new(tokens: Vec<Token>) -> Self {
        Self {
            tokens,
            pos: 0,
            next_marker: 0,
        }
    }

    fn error(&self, message: impl Into<String>) -> ParseError {
        ParseError {
            message: message.into(),
            position: self.peek().start,
        }
    }

    fn peek(&self) -> &Token {
        &self.tokens[self.pos.min(self.tokens.len() - 1)]
    }

    fn peek_at(&self, n: usize) -> &Token {
        &self.tokens[(self.pos + n).min(self.tokens.len() - 1)]
    }

    fn advance(&mut self) -> Token {
        let t = self.tokens[self.pos.min(self.tokens.len() - 1)].clone();
        if self.pos < self.tokens.len() - 1 {
            self.pos += 1;
        }
        t
    }

    fn at_eof(&self) -> bool {
        matches!(self.peek().kind, TokenKind::Eof)
    }

    fn peek_keyword(&self, kw: &str) -> bool {
        self.peek().is_keyword(kw)
    }

    fn eat_keyword(&mut self, kw: &str) -> bool {
        if self.peek_keyword(kw) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn expect_keyword(&mut self, kw: &str) -> PResult<()> {
        if self.eat_keyword(kw) {
            Ok(())
        } else {
            Err(self.error(format!("expected {}", kw.to_ascii_uppercase())))
        }
    }

    fn peek_symbol(&self, c: char) -> bool {
        matches!(self.peek().kind, TokenKind::Symbol(x) if x == c)
    }

    fn eat_symbol(&mut self, c: char) -> bool {
        if self.peek_symbol(c) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn expect_symbol(&mut self, c: char) -> PResult<()> {
        if self.eat_symbol(c) {
            Ok(())
        } else {
            Err(self.error(format!("expected `{c}`")))
        }
    }

    fn peek_operator(&self, op: &str) -> bool {
        matches!(&self.peek().kind, TokenKind::Operator(o) if *o == op)
    }

    fn eat_operator(&mut self, op: &str) -> bool {
        if self.peek_operator(op) {
            self.advance();
            true
        } else {
            false
        }
    }

    /// A CQL identifier. Unquoted identifiers are already lower-cased by the
    /// lexer; quoted identifiers keep their case.
    fn ident(&mut self) -> PResult<String> {
        match &self.peek().kind {
            TokenKind::Ident(s) | TokenKind::QuotedIdent(s) => {
                let s = s.clone();
                self.advance();
                Ok(s)
            }
            TokenKind::Eof => Err(self.error("unexpected end of statement")),
            _ => Err(self.error("expected an identifier")),
        }
    }

    fn string(&mut self) -> PResult<String> {
        match &self.peek().kind {
            TokenKind::String(s) => {
                let s = s.clone();
                self.advance();
                Ok(s)
            }
            _ => Err(self.error("expected a string literal")),
        }
    }

    fn table_ref(&mut self) -> PResult<TableRef> {
        let first = self.ident()?;
        if self.eat_symbol('.') {
            let second = self.ident()?;
            Ok(TableRef::new(Some(first), second))
        } else {
            Ok(TableRef::new(None, first))
        }
    }

    fn marker(&mut self) -> Expr {
        let name = match &self.peek().kind {
            TokenKind::BindMarker(name) => name.clone(),
            _ => None,
        };
        self.advance();
        let position = self.next_marker;
        self.next_marker += 1;
        Expr::BindMarker { name, position }
    }

    fn parse_statement(&mut self) -> PResult<Statement> {
        if self.peek_keyword("select") {
            return Ok(Statement::Select(self.parse_select()?));
        }
        if self.peek_keyword("insert") {
            return Ok(Statement::Insert(self.parse_insert()?));
        }
        if self.peek_keyword("update") {
            return Ok(Statement::Update(self.parse_update()?));
        }
        if self.peek_keyword("delete") {
            return Ok(Statement::Delete(self.parse_delete()?));
        }
        if self.peek_keyword("begin") {
            return Ok(Statement::Batch(self.parse_batch()?));
        }
        if self.peek_keyword("use") {
            self.advance();
            let ks = self.ident()?;
            return Ok(Statement::Use(ks));
        }
        if self.peek_keyword("create") {
            return self.parse_create();
        }
        if self.peek_keyword("alter") {
            return self.parse_alter();
        }
        if self.peek_keyword("drop") {
            return self.parse_drop();
        }
        if self.peek_keyword("truncate") {
            self.advance();
            self.eat_keyword("table");
            let table = self.table_ref()?;
            return Ok(Statement::Truncate { table });
        }
        if self.peek_keyword("grant") {
            self.advance();
            return Ok(Statement::Grant(self.parse_grant()?));
        }
        if self.peek_keyword("revoke") {
            self.advance();
            return Ok(Statement::Revoke(self.parse_grant()?));
        }
        if self.peek_keyword("list") {
            self.advance();
            if self.eat_keyword("roles") {
                let role = if self.eat_keyword("of") {
                    Some(self.ident()?)
                } else {
                    None
                };
                return Ok(Statement::ListRoles(ListRoles { role }));
            }
            self.eat_keyword("all");
            if self.eat_keyword("permissions") {
                let role = if self.eat_keyword("of") {
                    Some(self.ident()?)
                } else {
                    None
                };
                let resource = if self.eat_keyword("on") {
                    Some(self.parse_resource()?)
                } else {
                    None
                };
                return Ok(Statement::ListPermissions(ListPermissions {
                    permission: None,
                    resource,
                    role,
                }));
            }
            return Err(self.error("expected ROLES or ALL PERMISSIONS after LIST"));
        }
        Err(self.error("unrecognized CQL statement"))
    }

    // -- SELECT -------------------------------------------------------------

    fn parse_select(&mut self) -> PResult<SelectStatement> {
        self.expect_keyword("select")?;
        let json = self.eat_keyword("json");
        let distinct = self.eat_keyword("distinct");
        let mut items = Vec::new();
        if self.eat_symbol('*') {
            items.push(SelectItem::All);
        } else {
            loop {
                items.push(self.parse_select_item()?);
                if !self.eat_symbol(',') {
                    break;
                }
            }
        }
        self.expect_keyword("from")?;
        let table = self.table_ref()?;
        let where_clause = if self.eat_keyword("where") {
            self.parse_where()?
        } else {
            Vec::new()
        };
        let mut group_by = Vec::new();
        if self.eat_keyword("group") {
            self.expect_keyword("by")?;
            loop {
                group_by.push(self.ident()?);
                if !self.eat_symbol(',') {
                    break;
                }
            }
        }
        let mut order_by = Vec::new();
        if self.eat_keyword("order") {
            self.expect_keyword("by")?;
            loop {
                let col = self.ident()?;
                let asc = if self.eat_keyword("desc") {
                    false
                } else {
                    self.eat_keyword("asc");
                    true
                };
                order_by.push((col, asc));
                if !self.eat_symbol(',') {
                    break;
                }
            }
        }
        let per_partition_limit = if self.eat_keyword("per") {
            self.expect_keyword("partition")?;
            self.expect_keyword("limit")?;
            Some(self.parse_term()?)
        } else {
            None
        };
        let limit = if self.eat_keyword("limit") {
            Some(self.parse_term()?)
        } else {
            None
        };
        let allow_filtering = if self.eat_keyword("allow") {
            self.expect_keyword("filtering")?;
            true
        } else {
            false
        };
        Ok(SelectStatement {
            table,
            items,
            distinct,
            json,
            where_clause,
            order_by,
            limit,
            per_partition_limit,
            allow_filtering,
            group_by,
        })
    }

    fn parse_select_item(&mut self) -> PResult<SelectItem> {
        // Aggregate / function forms.
        if let TokenKind::Ident(name) = &self.peek().kind {
            let name = name.clone();
            if self.peek_at(1).kind == TokenKind::Symbol('(') {
                if name == "writetime" || name == "ttl" {
                    self.advance();
                    self.advance();
                    let col = self.ident()?;
                    self.expect_symbol(')')?;
                    return Ok(if name == "writetime" {
                        SelectItem::Writetime(col)
                    } else {
                        SelectItem::Ttl(col)
                    });
                }
                if matches!(name.as_str(), "count" | "sum" | "min" | "max" | "avg") {
                    self.advance();
                    self.advance();
                    let arg = if self.eat_symbol('*') {
                        None
                    } else if self.peek_symbol(')') {
                        None
                    } else {
                        Some(self.parse_term()?)
                    };
                    self.expect_symbol(')')?;
                    return Ok(SelectItem::Aggregate { name, arg });
                }
            }
        }
        if self.eat_symbol('*') {
            return Ok(SelectItem::All);
        }
        let col = self.ident()?;
        if self.eat_keyword("as") {
            let alias = self.ident()?;
            return Ok(SelectItem::Aliased {
                expr: Expr::Column(col),
                alias,
            });
        }
        Ok(SelectItem::Column(col))
    }

    fn parse_where(&mut self) -> PResult<Vec<Relation>> {
        let mut out = Vec::new();
        loop {
            out.push(self.parse_relation()?);
            if !self.eat_keyword("and") {
                break;
            }
        }
        Ok(out)
    }

    fn parse_relation(&mut self) -> PResult<Relation> {
        if self.peek_keyword("token") {
            self.advance();
            self.expect_symbol('(')?;
            // token(pk1, pk2)
            let mut cols = Vec::new();
            loop {
                cols.push(self.ident()?);
                if !self.eat_symbol(',') {
                    break;
                }
            }
            self.expect_symbol(')')?;
            let op = self.parse_compare_op()?;
            let value = self.parse_term()?;
            let mut relation = Relation {
                column: cols.join(","),
                op,
                value,
                values: Vec::new(),
                token: true,
                token_end: None,
            };
            if self.eat_keyword("and") && self.peek_keyword("token") {
                self.advance();
                self.expect_symbol('(')?;
                loop {
                    self.ident()?;
                    if !self.eat_symbol(',') {
                        break;
                    }
                }
                self.expect_symbol(')')?;
                let op2 = self.parse_compare_op()?;
                relation.token_end = Some((op2, self.parse_term()?));
            }
            return Ok(relation);
        }
        let column = self.ident()?;
        // Subscript / field on the left side only matters for assignments, but
        // `WHERE m['k'] = ?` is valid for collection elements.
        let mut subscript = None;
        if self.eat_symbol('[') {
            subscript = Some(self.parse_term()?);
            self.expect_symbol(']')?;
        }
        if self.eat_keyword("contains") {
            let key = self.eat_keyword("key");
            let value = self.parse_term()?;
            return Ok(Relation {
                column,
                op: if key {
                    CompareOp::ContainsKey
                } else {
                    CompareOp::Contains
                },
                value,
                values: Vec::new(),
                token: false,
                token_end: None,
            });
        }
        if self.eat_keyword("is") {
            self.expect_keyword("not")?;
            self.expect_keyword("null")?;
            return Ok(Relation {
                column,
                op: CompareOp::Ne,
                value: Expr::Null,
                values: Vec::new(),
                token: false,
                token_end: None,
            });
        }
        let op = self.parse_compare_op()?;
        if op == CompareOp::In {
            self.expect_symbol('(')?;
            let mut values = Vec::new();
            if !self.peek_symbol(')') {
                loop {
                    values.push(self.parse_term()?);
                    if !self.eat_symbol(',') {
                        break;
                    }
                }
            }
            self.expect_symbol(')')?;
            return Ok(Relation {
                column,
                op,
                value: Expr::Null,
                values,
                token: false,
                token_end: None,
            });
        }
        let value = self.parse_term()?;
        let column = match subscript {
            Some(s) => format!("{column}[{}]", expr_source(&s)),
            None => column,
        };
        Ok(Relation {
            column,
            op,
            value,
            values: Vec::new(),
            token: false,
            token_end: None,
        })
    }

    fn parse_compare_op(&mut self) -> PResult<CompareOp> {
        if self.eat_symbol('=') {
            return Ok(CompareOp::Eq);
        }
        for (op, kind) in [
            ("<=", CompareOp::Lte),
            (">=", CompareOp::Gte),
            ("!=", CompareOp::Ne),
            ("<>", CompareOp::Ne),
        ] {
            if self.eat_operator(op) {
                return Ok(kind);
            }
        }
        if self.eat_symbol('<') {
            return Ok(CompareOp::Lt);
        }
        if self.eat_symbol('>') {
            return Ok(CompareOp::Gt);
        }
        if self.eat_keyword("in") {
            return Ok(CompareOp::In);
        }
        if self.eat_keyword("like") {
            return Ok(CompareOp::Like);
        }
        Err(self.error("expected a comparison operator"))
    }

    // -- INSERT / UPDATE / DELETE ------------------------------------------

    fn parse_insert(&mut self) -> PResult<InsertStatement> {
        self.expect_keyword("insert")?;
        self.expect_keyword("into")?;
        let table = self.table_ref()?;
        if self.eat_keyword("json") {
            let json = self.parse_term()?;
            let if_not_exists = self.parse_if_not_exists()?;
            let (ttl, timestamp) = self.parse_using()?;
            return Ok(InsertStatement {
                table,
                columns: Vec::new(),
                values: Vec::new(),
                if_not_exists,
                ttl,
                timestamp,
                json: Some(json),
            });
        }
        self.expect_symbol('(')?;
        let mut columns = Vec::new();
        loop {
            columns.push(self.ident()?);
            if !self.eat_symbol(',') {
                break;
            }
        }
        self.expect_symbol(')')?;
        self.expect_keyword("values")?;
        self.expect_symbol('(')?;
        let mut values = Vec::new();
        if !self.peek_symbol(')') {
            loop {
                values.push(self.parse_term()?);
                if !self.eat_symbol(',') {
                    break;
                }
            }
        }
        self.expect_symbol(')')?;
        if columns.len() != values.len() {
            return Err(self.error("number of columns does not match number of values"));
        }
        let if_not_exists = self.parse_if_not_exists()?;
        let (ttl, timestamp) = self.parse_using()?;
        Ok(InsertStatement {
            table,
            columns,
            values,
            if_not_exists,
            ttl,
            timestamp,
            json: None,
        })
    }

    fn parse_if_not_exists(&mut self) -> PResult<bool> {
        if self.eat_keyword("if") {
            if self.eat_keyword("not") {
                self.expect_keyword("exists")?;
                return Ok(true);
            }
            return Err(self.error("expected NOT EXISTS after IF"));
        }
        Ok(false)
    }

    fn parse_using(&mut self) -> PResult<(Option<Expr>, Option<Expr>)> {
        let mut ttl = None;
        let mut timestamp = None;
        if self.eat_keyword("using") {
            loop {
                if self.eat_keyword("ttl") {
                    ttl = Some(self.parse_term()?);
                } else if self.eat_keyword("timestamp") {
                    timestamp = Some(self.parse_term()?);
                } else {
                    return Err(self.error("expected TTL or TIMESTAMP"));
                }
                if !self.eat_keyword("and") {
                    break;
                }
            }
        }
        Ok((ttl, timestamp))
    }

    fn parse_update(&mut self) -> PResult<UpdateStatement> {
        self.expect_keyword("update")?;
        let table = self.table_ref()?;
        let (ttl, timestamp) = self.parse_using()?;
        self.expect_keyword("set")?;
        let mut assignments = Vec::new();
        loop {
            assignments.push(self.parse_assignment()?);
            if !self.eat_symbol(',') {
                break;
            }
        }
        self.expect_keyword("where")?;
        let where_clause = self.parse_where()?;
        let (if_exists, conditions) = self.parse_conditions()?;
        Ok(UpdateStatement {
            table,
            assignments,
            where_clause,
            conditions,
            if_exists,
            ttl,
            timestamp,
        })
    }

    fn parse_assignment(&mut self) -> PResult<Assignment> {
        let column = self.ident()?;
        let mut path = Vec::new();
        loop {
            if self.eat_symbol('[') {
                path.push(self.parse_term()?);
                self.expect_symbol(']')?;
            } else if self.eat_symbol('.') {
                let field = self.ident()?;
                path.push(Expr::Bare(field));
            } else {
                break;
            }
        }
        if self.eat_operator("+=") {
            return Ok(Assignment::Add {
                column,
                value: self.parse_term()?,
            });
        }
        if self.eat_operator("-=") {
            return Ok(Assignment::Sub {
                column,
                value: self.parse_term()?,
            });
        }
        self.expect_symbol('=')?;
        // Counter / collection forms.
        let collection_rhs = matches!(
            self.peek_at(2).kind,
            TokenKind::Symbol('{') | TokenKind::Symbol('[') | TokenKind::Symbol('(')
        );
        if !collection_rhs
            && (self.peek_keyword("counter") || is_identifier_named(&self.peek().kind, &column))
        {
            // `c = c + 1`, `c = c - 1`
            // Only when followed by an operator; otherwise it is a plain value.
            if self.peek_at(1).kind == TokenKind::Symbol('+')
                || self.peek_at(1).kind == TokenKind::Symbol('-')
            {
                let op = match self.peek_at(1).kind {
                    TokenKind::Symbol('+') => '+',
                    TokenKind::Symbol('-') => '-',
                    _ => unreachable!(),
                };
                self.advance();
                self.advance();
                let value = self.parse_term()?;
                return Ok(if op == '+' {
                    Assignment::Add { column, value }
                } else {
                    Assignment::Sub { column, value }
                });
            }
        }
        let value = self.parse_term()?;
        // List forms: `l = l + [x]` or `l = [x] + l`.
        if let Expr::Column(c) = &value {
            if c == &column {
                if self.eat_symbol('+') {
                    let rhs = self.parse_term()?;
                    return Ok(Assignment::ListAppend { column, value: rhs });
                }
                if self.eat_symbol('-') {
                    let rhs = self.parse_term()?;
                    return Ok(Assignment::ListRemove { column, value: rhs });
                }
            }
        }
        if self.peek_symbol('+') {
            // `l = [x] + l`
            self.advance();
            let next_is_same_column = matches!(
                &self.peek().kind,
                TokenKind::Ident(s) | TokenKind::QuotedIdent(s) if s == &column
            );
            if next_is_same_column {
                self.advance();
                return Ok(Assignment::ListPrepend { column, value });
            }
            return Err(self.error("only `list = [x] + list` is supported"));
        }
        Ok(Assignment::Set {
            column,
            value,
            path,
        })
    }

    fn parse_conditions(&mut self) -> PResult<(bool, Vec<Relation>)> {
        if !self.eat_keyword("if") {
            return Ok((false, Vec::new()));
        }
        if self.eat_keyword("exists") {
            return Ok((true, Vec::new()));
        }
        let mut out = Vec::new();
        loop {
            let column = self.ident()?;
            let op = self.parse_compare_op()?;
            let value = self.parse_term()?;
            out.push(Relation {
                column,
                op,
                value,
                values: Vec::new(),
                token: false,
                token_end: None,
            });
            if !self.eat_keyword("and") {
                break;
            }
        }
        Ok((false, out))
    }

    fn parse_delete(&mut self) -> PResult<DeleteStatement> {
        self.expect_keyword("delete")?;
        let mut columns = Vec::new();
        if !self.peek_keyword("from") {
            loop {
                columns.push(self.ident()?);
                if !self.eat_symbol(',') {
                    break;
                }
            }
        }
        self.expect_keyword("from")?;
        let table = self.table_ref()?;
        let (_, timestamp) = self.parse_using()?;
        self.expect_keyword("where")?;
        let where_clause = self.parse_where()?;
        let (if_exists, conditions) = self.parse_conditions()?;
        Ok(DeleteStatement {
            table,
            columns,
            where_clause,
            conditions,
            if_exists,
            timestamp,
        })
    }

    // -- BATCH --------------------------------------------------------------

    fn parse_batch(&mut self) -> PResult<Batch> {
        self.expect_keyword("begin")?;
        let kind = if self.eat_keyword("unlogged") {
            BatchKind::Unlogged
        } else if self.eat_keyword("counter") {
            BatchKind::Counter
        } else {
            BatchKind::Logged
        };
        self.expect_keyword("batch")?;
        let (_, timestamp) = self.parse_using()?;
        let mut statements = Vec::new();
        loop {
            if self.eat_keyword("apply") {
                self.expect_keyword("batch")?;
                break;
            }
            if self.at_eof() {
                return Err(self.error("unterminated BATCH"));
            }
            if self.peek_keyword("insert") {
                statements.push(BatchStatement::Insert(self.parse_insert()?));
            } else if self.peek_keyword("update") {
                statements.push(BatchStatement::Update(self.parse_update()?));
            } else if self.peek_keyword("delete") {
                statements.push(BatchStatement::Delete(self.parse_delete()?));
            } else {
                return Err(self.error("only INSERT, UPDATE and DELETE are allowed in a BATCH"));
            }
            self.eat_symbol(';');
        }
        Ok(Batch {
            kind,
            statements,
            timestamp,
        })
    }

    // -- DDL ----------------------------------------------------------------

    fn parse_create(&mut self) -> PResult<Statement> {
        self.expect_keyword("create")?;
        if self.eat_keyword("keyspace") {
            let if_not_exists = self.parse_if_not_exists()?;
            let name = self.ident()?;
            let (replication, durable_writes) = if self.eat_keyword("with") {
                self.parse_keyspace_options()?
            } else {
                (BTreeMap::new(), true)
            };
            return Ok(Statement::CreateKeyspace(CreateKeyspace {
                name,
                if_not_exists,
                replication,
                durable_writes,
            }));
        }
        if self.eat_keyword("table") || self.eat_keyword("columnfamily") {
            return Ok(Statement::CreateTable(self.parse_create_table()?));
        }
        if self.eat_keyword("custom") {
            self.expect_keyword("index")?;
            return Ok(Statement::CreateIndex(self.parse_create_index(true)?));
        }
        if self.eat_keyword("index") {
            return Ok(Statement::CreateIndex(self.parse_create_index(false)?));
        }
        if self.eat_keyword("type") {
            return Ok(Statement::CreateType(self.parse_create_type()?));
        }
        if self.eat_keyword("materialized") {
            self.expect_keyword("view")?;
            return Ok(Statement::CreateView(self.parse_create_view()?));
        }
        if self.eat_keyword("role") || self.eat_keyword("user") {
            let if_not_exists = self.parse_if_not_exists()?;
            let name = self.ident()?;
            let mut superuser = false;
            let mut login = false;
            let mut password = None;
            if self.eat_keyword("with") {
                loop {
                    if self.eat_keyword("superuser") {
                        self.eat_symbol('=');
                        superuser = self.parse_bool()?;
                    } else if self.eat_keyword("login") {
                        self.eat_symbol('=');
                        login = self.parse_bool()?;
                    } else if self.eat_keyword("password") {
                        self.eat_symbol('=');
                        password = Some(self.string()?);
                    } else {
                        return Err(self.error("expected SUPERUSER, LOGIN or PASSWORD"));
                    }
                    if !self.eat_keyword("and") {
                        break;
                    }
                }
            }
            return Ok(Statement::CreateRole(CreateRole {
                name,
                if_not_exists,
                superuser,
                login,
                password,
            }));
        }
        Err(self.error("expected KEYSPACE, TABLE, INDEX, TYPE, VIEW or ROLE after CREATE"))
    }

    fn parse_create_table(&mut self) -> PResult<CreateTable> {
        let if_not_exists = self.parse_if_not_exists()?;
        let table = self.table_ref()?;
        self.expect_symbol('(')?;
        let mut columns = Vec::new();
        let mut partition_key = Vec::new();
        let mut clustering_key = Vec::new();
        loop {
            if self.eat_keyword("primary") {
                self.expect_keyword("key")?;
                self.expect_symbol('(')?;
                if self.eat_symbol('(') {
                    loop {
                        partition_key.push(self.ident()?);
                        if !self.eat_symbol(',') {
                            break;
                        }
                    }
                    self.expect_symbol(')')?;
                } else {
                    partition_key.push(self.ident()?);
                }
                while self.eat_symbol(',') {
                    clustering_key.push(self.ident()?);
                }
                self.expect_symbol(')')?;
            } else {
                let name = self.ident()?;
                let ty = self.parse_type_text()?;
                let mut kind = ColumnKindAst::Regular;
                if self.eat_keyword("static") {
                    kind = ColumnKindAst::Static;
                } else if self.eat_keyword("primary") {
                    self.expect_keyword("key")?;
                    kind = ColumnKindAst::PrimaryKey;
                    partition_key.push(name.clone());
                }
                columns.push(ColumnDefinition { name, ty, kind });
            }
            if !self.eat_symbol(',') {
                break;
            }
            if self.peek_symbol(')') {
                break;
            }
        }
        self.expect_symbol(')')?;
        let mut options = BTreeMap::new();
        let mut clustering_order = BTreeMap::new();
        let mut compact_storage = false;
        if self.eat_keyword("with") {
            loop {
                if self.eat_keyword("clustering") {
                    self.expect_keyword("order")?;
                    self.expect_keyword("by")?;
                    self.expect_symbol('(')?;
                    loop {
                        let col = self.ident()?;
                        let asc = if self.eat_keyword("desc") {
                            false
                        } else {
                            self.eat_keyword("asc");
                            true
                        };
                        clustering_order.insert(col, asc);
                        if !self.eat_symbol(',') {
                            break;
                        }
                    }
                    self.expect_symbol(')')?;
                } else if self.eat_keyword("compact") {
                    self.expect_keyword("storage")?;
                    compact_storage = true;
                } else {
                    let (k, v) = self.parse_option_assignment()?;
                    options.insert(k, v);
                }
                if !self.eat_keyword("and") {
                    break;
                }
            }
        }
        Ok(CreateTable {
            table,
            if_not_exists,
            columns,
            partition_key,
            clustering_key,
            options,
            clustering_order,
            compact_storage,
        })
    }

    fn parse_create_index(&mut self, custom: bool) -> PResult<CreateIndex> {
        let if_not_exists = self.parse_if_not_exists()?;
        // Optional index name before ON.
        let name = if !self.peek_keyword("on") {
            Some(self.ident()?)
        } else {
            None
        };
        self.expect_keyword("on")?;
        let table = self.table_ref()?;
        self.expect_symbol('(')?;
        let first = self.ident()?;
        let target = if self.eat_symbol('(') {
            let inner = self.ident()?;
            self.expect_symbol(')')?;
            match first.as_str() {
                "keys" => IndexTarget::Keys(inner),
                "values" => IndexTarget::Values(inner),
                "entries" => IndexTarget::Entries(inner),
                "full" => IndexTarget::Full(inner),
                other => {
                    return Err(self.error(format!("unknown index target function `{other}`")));
                }
            }
        } else {
            IndexTarget::Column
        };
        self.expect_symbol(')')?;
        let column = match &target {
            IndexTarget::Column => first.clone(),
            other => target_column(other),
        };
        let mut options = BTreeMap::new();
        if custom && self.eat_keyword("using") {
            let class = self.string()?;
            options.insert("class_name".into(), class);
            if self.eat_keyword("with") {
                options.extend(self.parse_option_map()?);
            }
        } else if self.eat_keyword("using") {
            let class = self.string()?;
            options.insert("class_name".into(), class);
        }
        if self.eat_keyword("with") {
            options.extend(self.parse_option_map()?);
        }
        Ok(CreateIndex {
            name,
            table,
            column,
            target,
            if_not_exists,
            options,
        })
    }

    fn parse_create_type(&mut self) -> PResult<CreateType> {
        let if_not_exists = self.parse_if_not_exists()?;
        let (keyspace, name) = self.qualified_type_name()?;
        self.expect_symbol('(')?;
        let mut fields = Vec::new();
        loop {
            let field = self.ident()?;
            let ty = self.parse_type_text()?;
            fields.push((field, ty));
            if !self.eat_symbol(',') {
                break;
            }
        }
        self.expect_symbol(')')?;
        Ok(CreateType {
            keyspace,
            name,
            if_not_exists,
            fields,
        })
    }

    fn qualified_type_name(&mut self) -> PResult<(Option<String>, String)> {
        let first = self.ident()?;
        if self.eat_symbol('.') {
            let second = self.ident()?;
            Ok((Some(first), second))
        } else {
            Ok((None, first))
        }
    }

    fn parse_create_view(&mut self) -> PResult<CreateView> {
        let if_not_exists = self.parse_if_not_exists()?;
        let view = self.table_ref()?;
        self.expect_keyword("as")?;
        let select = self.parse_select()?;
        self.expect_keyword("primary")?;
        self.expect_keyword("key")?;
        self.expect_symbol('(')?;
        let mut partition_key = Vec::new();
        let mut clustering_key = Vec::new();
        if self.eat_symbol('(') {
            loop {
                partition_key.push(self.ident()?);
                if !self.eat_symbol(',') {
                    break;
                }
            }
            self.expect_symbol(')')?;
        } else {
            partition_key.push(self.ident()?);
        }
        while self.eat_symbol(',') {
            clustering_key.push(self.ident()?);
        }
        self.expect_symbol(')')?;
        let mut options = BTreeMap::new();
        if self.eat_keyword("with") {
            loop {
                let (k, v) = self.parse_option_assignment()?;
                options.insert(k, v);
                if !self.eat_keyword("and") {
                    break;
                }
            }
        }
        Ok(CreateView {
            view,
            base: select.table.clone(),
            if_not_exists,
            partition_key,
            clustering_key,
            columns: select.items,
            where_clause: select.where_clause,
            options,
        })
    }

    fn parse_alter(&mut self) -> PResult<Statement> {
        self.expect_keyword("alter")?;
        if self.eat_keyword("keyspace") {
            let name = self.ident()?;
            let mut replication = None;
            let mut durable_writes = None;
            if self.eat_keyword("with") {
                loop {
                    if self.eat_keyword("replication") {
                        self.eat_symbol('=');
                        replication = Some(self.parse_option_map()?);
                    } else if self.eat_keyword("durable") {
                        self.expect_keyword("writes")?;
                        self.eat_symbol('=');
                        durable_writes = Some(self.parse_bool()?);
                    } else {
                        let (k, v) = self.parse_option_assignment()?;
                        if k == "replication" {
                            replication = Some(parse_inline_options(&v));
                        } else if k == "durable_writes" {
                            durable_writes = Some(v.eq_ignore_ascii_case("true"));
                        } else {
                            return Err(self.error(format!("unknown keyspace option `{k}`")));
                        }
                    }
                    if !self.eat_keyword("and") {
                        break;
                    }
                }
            }
            return Ok(Statement::AlterKeyspace(AlterKeyspace {
                name,
                replication,
                durable_writes,
            }));
        }
        if self.eat_keyword("table") || self.eat_keyword("columnfamily") {
            let table = self.table_ref()?;
            let op = if self.eat_keyword("add") {
                self.eat_symbol('(');
                let mut cols = Vec::new();
                loop {
                    let name = self.ident()?;
                    let ty = self.parse_type_text()?;
                    let kind = if self.eat_keyword("static") {
                        ColumnKindAst::Static
                    } else {
                        ColumnKindAst::Regular
                    };
                    cols.push(ColumnDefinition { name, ty, kind });
                    if !self.eat_symbol(',') {
                        break;
                    }
                }
                self.eat_symbol(')');
                AlterTableOp::Add(cols)
            } else if self.eat_keyword("drop") {
                self.eat_symbol('(');
                let mut cols = Vec::new();
                loop {
                    cols.push(self.ident()?);
                    if !self.eat_symbol(',') {
                        break;
                    }
                }
                self.eat_symbol(')');
                AlterTableOp::Drop(cols)
            } else if self.eat_keyword("rename") {
                let mut pairs = Vec::new();
                loop {
                    let from = self.ident()?;
                    self.expect_keyword("to")?;
                    let to = self.ident()?;
                    pairs.push((from, to));
                    if !self.eat_keyword("and") {
                        break;
                    }
                }
                AlterTableOp::Rename(pairs)
            } else if self.eat_keyword("with") {
                let mut options = BTreeMap::new();
                loop {
                    let (k, v) = self.parse_option_assignment()?;
                    options.insert(k, v);
                    if !self.eat_keyword("and") {
                        break;
                    }
                }
                AlterTableOp::With(options)
            } else {
                return Err(self.error("expected ADD, DROP, RENAME or WITH"));
            };
            return Ok(Statement::AlterTable(AlterTable { table, op }));
        }
        if self.eat_keyword("type") {
            let (keyspace, name) = self.qualified_type_name()?;
            let mut add = Vec::new();
            let mut rename = Vec::new();
            if self.eat_keyword("add") {
                self.eat_symbol('(');
                loop {
                    let field = self.ident()?;
                    let ty = self.parse_type_text()?;
                    add.push((field, ty));
                    if !self.eat_symbol(',') {
                        break;
                    }
                }
                self.eat_symbol(')');
            } else if self.eat_keyword("rename") {
                loop {
                    let from = self.ident()?;
                    self.expect_keyword("to")?;
                    let to = self.ident()?;
                    rename.push((from, to));
                    if !self.eat_keyword("and") {
                        break;
                    }
                }
            } else {
                return Err(self.error("expected ADD or RENAME"));
            }
            return Ok(Statement::AlterType(AlterType {
                keyspace,
                name,
                add,
                rename,
            }));
        }
        if self.eat_keyword("role") || self.eat_keyword("user") {
            let name = self.ident()?;
            let mut superuser = None;
            let mut login = None;
            let mut password = None;
            if self.eat_keyword("with") {
                loop {
                    if self.eat_keyword("superuser") {
                        self.eat_symbol('=');
                        superuser = Some(self.parse_bool()?);
                    } else if self.eat_keyword("login") {
                        self.eat_symbol('=');
                        login = Some(self.parse_bool()?);
                    } else if self.eat_keyword("password") {
                        self.eat_symbol('=');
                        password = Some(self.string()?);
                    } else {
                        return Err(self.error("expected SUPERUSER, LOGIN or PASSWORD"));
                    }
                    if !self.eat_keyword("and") {
                        break;
                    }
                }
            }
            return Ok(Statement::AlterRole(AlterRole {
                name,
                superuser,
                login,
                password,
            }));
        }
        Err(self.error("expected KEYSPACE, TABLE, TYPE or ROLE after ALTER"))
    }

    fn parse_drop(&mut self) -> PResult<Statement> {
        self.expect_keyword("drop")?;
        if self.eat_keyword("keyspace") {
            let if_exists = self.parse_if_exists()?;
            let name = self.ident()?;
            return Ok(Statement::DropKeyspace { name, if_exists });
        }
        if self.eat_keyword("table") || self.eat_keyword("columnfamily") {
            let if_exists = self.parse_if_exists()?;
            let table = self.table_ref()?;
            return Ok(Statement::DropTable { table, if_exists });
        }
        if self.eat_keyword("index") {
            let if_exists = self.parse_if_exists()?;
            let (keyspace, name) = self.qualified_type_name()?;
            return Ok(Statement::DropIndex {
                keyspace,
                name,
                if_exists,
            });
        }
        if self.eat_keyword("type") {
            let if_exists = self.parse_if_exists()?;
            let (keyspace, name) = self.qualified_type_name()?;
            return Ok(Statement::DropType {
                keyspace,
                name,
                if_exists,
            });
        }
        if self.eat_keyword("materialized") {
            self.expect_keyword("view")?;
            let if_exists = self.parse_if_exists()?;
            let view = self.table_ref()?;
            return Ok(Statement::DropView { view, if_exists });
        }
        if self.eat_keyword("role") || self.eat_keyword("user") {
            let if_exists = self.parse_if_exists()?;
            let name = self.ident()?;
            return Ok(Statement::DropRole { name, if_exists });
        }
        Err(self.error("expected KEYSPACE, TABLE, INDEX, TYPE, VIEW or ROLE after DROP"))
    }

    fn parse_if_exists(&mut self) -> PResult<bool> {
        if self.eat_keyword("if") {
            self.expect_keyword("exists")?;
            return Ok(true);
        }
        Ok(false)
    }

    fn parse_keyspace_options(&mut self) -> PResult<(BTreeMap<String, String>, bool)> {
        let mut replication = BTreeMap::new();
        let mut durable_writes = true;
        loop {
            if self.eat_keyword("replication") {
                self.eat_symbol('=');
                replication = self.parse_option_map()?;
            } else if self.eat_keyword("durable") {
                self.expect_keyword("writes")?;
                self.eat_symbol('=');
                durable_writes = self.parse_bool()?;
            } else {
                let (k, v) = self.parse_option_assignment()?;
                if k == "replication" {
                    replication = parse_inline_options(&v);
                } else if k == "durable_writes" {
                    durable_writes = v.eq_ignore_ascii_case("true");
                } else {
                    return Err(self.error(format!("unknown keyspace option `{k}`")));
                }
            }
            if !self.eat_keyword("and") {
                break;
            }
        }
        Ok((replication, durable_writes))
    }

    fn parse_option_assignment(&mut self) -> PResult<(String, String)> {
        let key = self.ident()?;
        self.expect_symbol('=')?;
        let value = self.parse_option_value()?;
        Ok((key, value))
    }

    fn parse_option_value(&mut self) -> PResult<String> {
        match &self.peek().kind {
            TokenKind::String(s) => {
                let s = s.clone();
                self.advance();
                Ok(s)
            }
            TokenKind::Number(n) => {
                let n = n.clone();
                self.advance();
                Ok(n)
            }
            TokenKind::Ident(s) => {
                let s = s.clone();
                self.advance();
                Ok(s)
            }
            TokenKind::Symbol('{') => {
                let map = self.parse_option_map()?;
                Ok(format_inline_options(&map))
            }
            TokenKind::Symbol('[') => {
                self.advance();
                let mut items = Vec::new();
                if !self.peek_symbol(']') {
                    loop {
                        items.push(self.parse_option_value()?);
                        if !self.eat_symbol(',') {
                            break;
                        }
                    }
                }
                self.expect_symbol(']')?;
                Ok(format!("[{}]", items.join(",")))
            }
            _ => Err(self.error("expected an option value")),
        }
    }

    /// Parse `{ 'k': v, ... }`.
    fn parse_option_map(&mut self) -> PResult<BTreeMap<String, String>> {
        self.expect_symbol('{')?;
        let mut map = BTreeMap::new();
        if !self.peek_symbol('}') {
            loop {
                let key = match &self.peek().kind {
                    TokenKind::String(s) | TokenKind::Ident(s) | TokenKind::QuotedIdent(s) => {
                        let s = s.clone();
                        self.advance();
                        s
                    }
                    _ => return Err(self.error("expected an option key")),
                };
                self.expect_symbol(':')?;
                let value = self.parse_option_value()?;
                map.insert(key, value);
                if !self.eat_symbol(',') {
                    break;
                }
            }
        }
        self.expect_symbol('}')?;
        Ok(map)
    }

    fn parse_bool(&mut self) -> PResult<bool> {
        match &self.peek().kind {
            TokenKind::Ident(s) if s.eq_ignore_ascii_case("true") => {
                self.advance();
                Ok(true)
            }
            TokenKind::Ident(s) if s.eq_ignore_ascii_case("false") => {
                self.advance();
                Ok(false)
            }
            TokenKind::String(s) if s.eq_ignore_ascii_case("true") => {
                self.advance();
                Ok(true)
            }
            TokenKind::String(s) if s.eq_ignore_ascii_case("false") => {
                self.advance();
                Ok(false)
            }
            _ => Err(self.error("expected true or false")),
        }
    }

    fn parse_term(&mut self) -> PResult<Expr> {
        match &self.peek().kind {
            TokenKind::BindMarker(_) => Ok(self.marker()),
            TokenKind::String(s) => {
                let s = s.clone();
                self.advance();
                Ok(Expr::Text(s))
            }
            TokenKind::Blob(b) => {
                let b = b.clone();
                self.advance();
                Ok(Expr::Blob(b))
            }
            TokenKind::Number(n) => {
                let n = n.clone();
                self.advance();
                Ok(Expr::Bare(n))
            }
            TokenKind::Uuid(uuid) => {
                let uuid = uuid.clone();
                self.advance();
                Ok(Expr::Bare(uuid))
            }
            TokenKind::Symbol('[') => {
                self.advance();
                let mut items = Vec::new();
                if !self.peek_symbol(']') {
                    loop {
                        items.push(self.parse_term()?);
                        if !self.eat_symbol(',') {
                            break;
                        }
                    }
                }
                self.expect_symbol(']')?;
                Ok(Expr::List(items))
            }
            TokenKind::Symbol('(') => {
                self.advance();
                let mut items = Vec::new();
                if !self.peek_symbol(')') {
                    loop {
                        items.push(self.parse_term()?);
                        if !self.eat_symbol(',') {
                            break;
                        }
                    }
                }
                self.expect_symbol(')')?;
                Ok(Expr::Tuple(items))
            }
            TokenKind::Symbol('{') => {
                self.advance();
                if self.eat_symbol('}') {
                    return Ok(Expr::Set(Vec::new()));
                }
                // A bare/quoted identifier key marks a UDT literal.
                let is_udt = matches!(
                    self.peek().kind,
                    TokenKind::Ident(_) | TokenKind::QuotedIdent(_)
                ) && self.peek_at(1).kind == TokenKind::Symbol(':');
                if is_udt {
                    let mut fields = Vec::new();
                    loop {
                        let name = self.ident()?;
                        self.expect_symbol(':')?;
                        fields.push((name, self.parse_term()?));
                        if !self.eat_symbol(',') {
                            break;
                        }
                    }
                    self.expect_symbol('}')?;
                    return Ok(Expr::Udt(fields));
                }
                let first = self.parse_term()?;
                if self.eat_symbol(':') {
                    let mut entries = vec![(first, self.parse_term()?)];
                    while self.eat_symbol(',') {
                        let k = self.parse_term()?;
                        self.expect_symbol(':')?;
                        entries.push((k, self.parse_term()?));
                    }
                    self.expect_symbol('}')?;
                    return Ok(Expr::Map(entries));
                }
                let mut items = vec![first];
                while self.eat_symbol(',') {
                    items.push(self.parse_term()?);
                }
                self.expect_symbol('}')?;
                Ok(Expr::Set(items))
            }
            TokenKind::Symbol('-') => {
                self.advance();
                let inner = self.parse_term()?;
                Ok(Expr::Unary {
                    op: '-',
                    expr: Box::new(inner),
                })
            }
            TokenKind::Symbol('+') => {
                self.advance();
                let inner = self.parse_term()?;
                Ok(Expr::Unary {
                    op: '+',
                    expr: Box::new(inner),
                })
            }
            TokenKind::Ident(name) => {
                let name = name.clone();
                if self.peek_at(1).kind == TokenKind::Symbol('(') {
                    self.advance();
                    self.advance();
                    let mut args = Vec::new();
                    if !self.peek_symbol(')') {
                        loop {
                            args.push(self.parse_term()?);
                            if !self.eat_symbol(',') {
                                break;
                            }
                        }
                    }
                    self.expect_symbol(')')?;
                    return Ok(Expr::Function { name, args });
                }
                self.advance();
                match name.as_str() {
                    "null" => Ok(Expr::Null),
                    "true" | "false" => Ok(Expr::Bare(name)),
                    _ => Ok(Expr::Column(name)),
                }
            }
            TokenKind::QuotedIdent(s) => {
                let s = s.clone();
                self.advance();
                Ok(Expr::Column(s))
            }
            _ => Err(self.error("expected a value")),
        }
    }

    /// Parse a CQL type from tokens into its canonical source text. Handles
    /// nesting (`map<text, frozen<list<int>>>`) and quoted UDT names.
    fn parse_type_text(&mut self) -> PResult<String> {
        let base = match &self.peek().kind {
            TokenKind::Ident(s) => {
                let s = s.clone();
                self.advance();
                s
            }
            TokenKind::QuotedIdent(s) => {
                let s = format!("\"{s}\"");
                self.advance();
                s
            }
            _ => return Err(self.error("expected a CQL type")),
        };
        if self.eat_symbol('<') {
            let mut parts = Vec::new();
            loop {
                parts.push(self.parse_type_text()?);
                if !self.eat_symbol(',') {
                    break;
                }
            }
            self.expect_symbol('>')?;
            return Ok(format!("{base}<{}>", parts.join(", ")));
        }
        Ok(base)
    }

    fn parse_grant(&mut self) -> PResult<Grant> {
        let permission = if self.eat_keyword("all") {
            "ALL".to_string()
        } else {
            self.ident()?.to_ascii_uppercase()
        };
        self.expect_keyword("on")?;
        let resource = self.parse_resource()?;
        self.expect_keyword("to").or_else(|_| self.expect_keyword("from"))?;
        let role = self.ident()?;
        Ok(Grant {
            permission,
            resource,
            role,
        })
    }

    fn parse_resource(&mut self) -> PResult<Resource> {
        if self.eat_keyword("all") {
            self.expect_keyword("keyspaces")?;
            return Ok(Resource::AllKeyspaces);
        }
        if self.eat_keyword("keyspace") {
            return Ok(Resource::Keyspace(self.ident()?));
        }
        if self.eat_keyword("table") {
            // `ON TABLE ks.t` or `ON ks.t`
            if self.peek_keyword("all") {
                self.advance();
                self.expect_keyword("keyspaces")?;
                return Ok(Resource::AllKeyspaces);
            }
            return Ok(Resource::Table(self.table_ref()?));
        }
        if self.eat_keyword("role") {
            return Ok(Resource::Role(self.ident()?));
        }
        // Bare `ks.table` is a table resource in GRANT.
        Ok(Resource::Table(self.table_ref()?))
    }
}

fn target_column(target: &IndexTarget) -> String {
    match target {
        IndexTarget::Column => String::new(),
        IndexTarget::Keys(c)
        | IndexTarget::Values(c)
        | IndexTarget::Entries(c)
        | IndexTarget::Full(c) => c.clone(),
    }
}

/// Parse the `WHERE` body of a stored filter (materialized views, saved query
/// fragments) without needing a full statement.
pub fn parse_where(input: &str) -> PResult<Vec<crate::ast::Relation>> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    match parse(&format!("SELECT * FROM t WHERE {trimmed}"))? {
        Statement::Select(select) => Ok(select.where_clause),
        _ => Err(ParseError {
            message: "expected a WHERE expression".into(),
            position: 0,
        }),
    }
}

pub fn format_inline_options(map: &BTreeMap<String, String>) -> String {
    let inner: Vec<String> = map
        .iter()
        .map(|(k, v)| format!("'{k}': '{v}'"))
        .collect();
    format!("{{{}}}", inner.join(", "))
}

fn parse_inline_options(text: &str) -> BTreeMap<String, String> {
    // Accept `{'class': 'X', 'rf': '3'}` returned by option parsing.
    let mut out = BTreeMap::new();
    let trimmed = text.trim().trim_start_matches('{').trim_end_matches('}');
    for part in trimmed.split(',') {
        let Some((k, v)) = part.split_once(':') else {
            continue;
        };
        let k = k.trim().trim_matches('\'').trim_matches('"').to_string();
        let v = v.trim().trim_matches('\'').trim_matches('"').to_string();
        if !k.is_empty() {
            out.insert(k, v);
        }
    }
    out
}

fn expr_source(expr: &Expr) -> String {
    match expr {
        Expr::Text(s) => format!("'{s}'"),
        Expr::Bare(s) => s.clone(),
        Expr::Null => "null".into(),
        _ => "?".into(),
    }
}

fn is_identifier_named(kind: &TokenKind, name: &str) -> bool {
    matches!(kind, TokenKind::Ident(s) if s == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_select_with_restrictions_and_paging() {
        let stmt = parse(
            "SELECT id, writetime(v) FROM ks.t WHERE k = ? AND c > 10 AND c < 20 ORDER BY c DESC LIMIT 5 ALLOW FILTERING",
        )
        .unwrap();
        let Statement::Select(s) = stmt else {
            panic!()
        };
        assert_eq!(s.table.qualified(), "ks.t");
        assert_eq!(s.items.len(), 2);
        assert_eq!(s.where_clause.len(), 3);
        assert_eq!(s.where_clause[1].op, CompareOp::Gt);
        assert_eq!(s.order_by, vec![("c".into(), false)]);
        assert!(s.limit.is_some());
        assert!(s.allow_filtering);
    }

    #[test]
    fn parses_insert_update_delete() {
        let Statement::Insert(i) = parse("INSERT INTO t (a,b) VALUES (?, 'x') IF NOT EXISTS USING TTL 60 AND TIMESTAMP 5").unwrap() else {
            panic!()
        };
        assert_eq!(i.columns, vec!["a", "b"]);
        assert!(i.if_not_exists);
        assert!(i.ttl.is_some());
        assert!(i.timestamp.is_some());

        let Statement::Update(u) = parse(
            "UPDATE t USING TTL 10 SET a = ?, m['k'] = 1, c = c + 1 WHERE k = 1 IF a = 3",
        )
        .unwrap() else {
            panic!()
        };
        assert_eq!(u.assignments.len(), 3);
        assert_eq!(u.conditions.len(), 1);

        let Statement::Delete(d) = parse("DELETE a, b FROM t WHERE k = 1").unwrap() else {
            panic!()
        };
        assert_eq!(d.columns, vec!["a", "b"]);
    }

    #[test]
    fn parses_create_table_with_composite_key() {
        let Statement::CreateTable(t) = parse(
            "CREATE TABLE IF NOT EXISTS ks.events (tenant text, id uuid, at timestamp, v text, PRIMARY KEY ((tenant, id), at)) WITH CLUSTERING ORDER BY (at DESC) AND gc_grace_seconds = 100",
        )
        .unwrap() else {
            panic!()
        };
        assert_eq!(t.partition_key, vec!["tenant", "id"]);
        assert_eq!(t.clustering_key, vec!["at"]);
        assert_eq!(t.clustering_order.get("at"), Some(&false));
        assert_eq!(t.options.get("gc_grace_seconds").unwrap(), "100");
        assert!(t.if_not_exists);
    }

    #[test]
    fn parses_keyspace_and_types() {
        let Statement::CreateKeyspace(k) = parse(
            "CREATE KEYSPACE ks WITH replication = {'class': 'NetworkTopologyStrategy', 'dc1': '3'} AND durable_writes = false",
        )
        .unwrap() else {
            panic!()
        };
        assert_eq!(k.replication.get("dc1").unwrap(), "3");
        assert!(!k.durable_writes);

        let Statement::CreateType(t) =
            parse("CREATE TYPE ks.address (street text, zip int)").unwrap()
        else {
            panic!()
        };
        assert_eq!(t.fields.len(), 2);
    }

    #[test]
    fn parses_batch_and_index_and_view() {
        let Statement::Batch(b) = parse(
            "BEGIN UNLOGGED BATCH INSERT INTO t (a) VALUES (1); UPDATE t SET b = 2 WHERE a = 1; APPLY BATCH",
        )
        .unwrap() else {
            panic!()
        };
        assert_eq!(b.kind, BatchKind::Unlogged);
        assert_eq!(b.statements.len(), 2);

        let Statement::CreateIndex(i) =
            parse("CREATE INDEX IF NOT EXISTS idx ON ks.t (KEYS(m))").unwrap()
        else {
            panic!()
        };
        assert!(matches!(i.target, IndexTarget::Keys(_)));
        assert!(i.if_not_exists);

        let Statement::CreateView(v) = parse(
            "CREATE MATERIALIZED VIEW ks.v AS SELECT a, b, c FROM ks.t WHERE a IS NOT NULL AND b IS NOT NULL PRIMARY KEY (a, b)",
        )
        .unwrap() else {
            panic!()
        };
        assert_eq!(v.partition_key, vec!["a"]);
        assert_eq!(v.clustering_key, vec!["b"]);
    }

    #[test]
    fn rejects_unknown_statements() {
        assert!(parse("VACUUM t").is_err());
        assert!(parse("SELECT FROM").is_err());
        assert!(parse("INSERT INTO t (a) VALUES (1, 2)").is_err());
    }

    #[test]
    fn bind_markers_are_positional_in_source_order() {
        let Statement::Insert(i) = parse("INSERT INTO t (a, b, c) VALUES (?, :two, ?)").unwrap() else {
            panic!()
        };
        let mut positions = Vec::new();
        for v in &i.values {
            let mut marks = Vec::new();
            bind_markers(v, &mut marks);
            positions.extend(marks);
        }
        assert_eq!(positions, vec![(0, None), (1, Some("two".into())), (2, None)]);
    }
}
