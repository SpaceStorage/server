# Contract — `chsql` tokens, AST, and W1 grammar

**Feature**: `specs/025-clickhouse-analytics` | **W1** | **Date**: 2026-12-03

**Owner**: `crates/chsql` (new, always-built workspace member).
**Consumers**: `crates/columnar` (via `crates/query` IR only), `crates/handler-clickhouse` (calls
`chsql` under the `clickhouse` feature).
**Normative for**: FR-CH-001–006, FR-CH-024, FR-CH-041/045/055/058, Q1.

`chsql` never touches storage, WAL, sockets, or the catalog. It produces a typed AST, then resolves
it against a `ColumnarTableInfo` supplied by `ColumnarCatalog`, then lowers to the `005` relational
IR (`contracts/ir-lowering.md`). No `starts_with`, `contains`, or regex classifies a ClickHouse
statement.

## 1. Module layout

```text
crates/chsql/src/
├── lib.rs          pub API: parse, bind, lower, ClickHouseError
├── token.rs        Token, TokenKind, Span
├── lexer.rs        Lexer (spans, comments, quoted identifiers)
├── ast.rs          Statement + expression AST (this document)
├── parser/
│   ├── mod.rs      Recursive-descent entry + error recovery stops
│   ├── stmt.rs     CREATE / DROP / INSERT / SELECT
│   ├── expr.rs     Pratt expression parser
│   └── types.rs    TypeName parser
├── sema.rs         name resolution + type checking → BoundStatement
├── lower.rs        BoundStatement → RelationalPlan
└── refusal.rs      ClickHouseError → code/name/message
```

## 2. Lexical contract

### 2.1 Tokens

`Token { kind: TokenKind, span: Span, text: String }`, `Span { start: u32, end: u32 }` where
offsets are **byte** offsets into the original UTF-8 statement. Every AST node carries a `Span`
(the node's start and its last token's end).

`TokenKind` (W1 complete set):

| Group | Kinds |
|---|---|
| identifiers | `Ident`, `QuotedIdent` (backtick or `"`), `Keyword(Keyword)` |
| literals | `Integer`, `Float`, `String` (single-quoted, `''` escape, backslash escapes), `DateLit`, `DateTimeLit` |
| punctuation | `(`, `)`, `,`, `.`, `;`, `*`, `+`, `-`, `/`, `%` |
| comparison | `=`, `==`, `!=`, `<>`, `<`, `<=`, `>`, `>=` |
| other | `Comment` (skipped), `Eof` |

Rules:

1. Keywords are case-insensitive; identifiers keep their case and are compared case-sensitively
   (ClickHouse semantics).
2. Double-quoted and backticked identifiers unescape `\\` and the quote character; both forms are
   equivalent.
3. Strings are single-quoted only in W1. Double-quoted text is an identifier, never a string —
   accepting it as a string would silently change ClickHouse semantics.
4. `--` and `#` comments run to end of line; `/* … */` does not nest (ClickHouse does not nest).
5. Numeric literals: decimal integers with optional `_` separators are **not** accepted in W1;
   `0x` hex integers are accepted; floats require a `.` or exponent. A leading `-` is a unary
   operator, not part of the literal (`-9223372036854775808` is parsed as unary minus over
   `9223372036854775808`, then type-checked specially for the minimum values).
6. `DateLit` is a string literal in the context of a `Date`/`DateTime` column; the lexer produces a
   plain `String` and `sema` converts it. This keeps the lexer context-free.
7. Unterminated string/comment/quoted identifier is `62 SYNTAX_ERROR` at the opening span.
8. Multi-statement input is split by the parser at top-level `;`; W1 executes exactly one statement
   per request and refuses a second non-empty statement with `48` naming "multi-statement batches"
   (FR-CH-023 is W2).

### 2.2 Refusal after lexing

A token the lexer cannot produce (e.g. `{`, `@`, `\`` unbalanced) is a `62` with the byte span and
the offending character. The lexer never panics and never drops input silently.

## 3. Grammar (W1 subset)

```ebnf
statement       = create-table | drop-table | insert | select | explain ;
explain         = "EXPLAIN" statement ;

create-table    = "CREATE" "TABLE" [ "IF" "NOT" "EXISTS" ] qualified-name
                  "(" column-def { "," column-def } ")"
                  "ENGINE" "=" "MergeTree" "(" ")"
                  [ "PARTITION" "BY" partition-expr ]
                  "ORDER" "BY" order-expr
                  [ "PRIMARY" "KEY" order-expr ]
                  [ "SETTINGS" setting { "," setting } ] ;

column-def      = ident type-name [ "DEFAULT" literal ] [ "COMMENT" string ] ;

partition-expr  = ("toYYYYMM" | "toYYYYMMDD") "(" ident ")"
                | ident ;

order-expr      = ident | "(" ident { "," ident } ")" ;

setting         = ident "=" literal ;

drop-table      = "DROP" "TABLE" [ "IF" "EXISTS" ] qualified-name [ "SYNC" ] ;

insert          = "INSERT" "INTO" qualified-name [ "(" ident { "," ident } ")" ]
                  "VALUES" row { "," row } ;

row             = "(" expr { "," expr } ")" ;

select          = "SELECT" projection { "," projection }
                  "FROM" qualified-name
                  [ "WHERE" expr ]
                  [ "ORDER" "BY" order-item { "," order-item } ]
                  [ "LIMIT" integer [ "OFFSET" integer ] ]
                  [ "FORMAT" ident ] ;

projection      = "*" | ident [ "AS" ident ] | ident ;

order-item      = ident [ "ASC" | "DESC" ] [ "NULLS" ("FIRST" | "LAST") ] ;

expr            = or-expr ;
or-expr         = and-expr { "OR" and-expr } ;
and-expr        = not-expr { "AND" not-expr } ;
not-expr        = [ "NOT" ] predicate ;
predicate       = additive [ compare-op additive
                          | [ "NOT" ] "BETWEEN" additive "AND" additive
                          | [ "NOT" ] "IN" "(" additive { "," additive } ")" ] ;
additive        = multiplicative { ("+" | "-") multiplicative } ;
multiplicative  = unary { ("*" | "/" | "%") unary } ;
unary           = [ "-" ] primary ;
primary         = literal | qualified-name | "(" expr ")" ;
```

`qualified-name = [ ident "." ] ident` — the first part is a database, the second a table or column
qualifier. Three-part names are refused `48`.

### 3.1 What W1 accepts and refuses, by clause

| Clause / form | W1 | Error when refused |
|---|---|---|
| `CREATE TABLE … ENGINE = MergeTree()` | yes | — |
| `ENGINE = Log/TinyLog/…/Distributed/Replicated*` | no | `48`, names the engine |
| `ORDER BY (a, b)` / `ORDER BY a` | yes | — |
| `ORDER BY expr` (non-column) | no | `48`, names "ORDER BY expression" |
| `PARTITION BY toYYYYMM(col)` / `toYYYYMMDD(col)` | yes (`Date`/`DateTime`) | — |
| `PARTITION BY col` (bare) | yes only when `col` is `Date`/`DateTime` | `53` when the column is not date-like |
| any other `PARTITION BY` expression | no | `48`, names the expression |
| `PRIMARY KEY` prefix of `ORDER BY` | yes | — |
| `PRIMARY KEY` not a prefix | no | `36` |
| `SETTINGS index_granularity = N` | yes (only accepted key) | — |
| `SETTINGS storage_policy` / any other key | no | `36`, names the key |
| `DEFAULT literal` | yes | — |
| `DEFAULT expr` / `MATERIALIZED` / `ALIAS` | no | `48` |
| `DROP TABLE [IF EXISTS]` | yes | — |
| `DROP TABLE … SYNC` | yes (no-op: W1 delete is synchronous) | — |
| `EXPLAIN <statement>` | yes; delegates to the inner statement | same code/identifier as the inner statement |
| `TRUNCATE` / `RENAME` / `EXCHANGE` | no | `48` |
| `INSERT … VALUES` | yes | — |
| `INSERT … SELECT` | yes | — |
| `INSERT … FORMAT` | no | `48` |
| `SELECT` projection / `WHERE` / `ORDER BY` / `LIMIT`/`OFFSET` / `FORMAT` | yes | — |
| `DISTINCT`, `GROUP BY`, `HAVING`, `JOIN`, `PREWHERE`, `ARRAY JOIN`, `FINAL`, `SAMPLE` | no | `48`, names the clause |
| `WITH`, subquery, `UNION`, window `OVER` | no | `48`, names the construct |
| function call `f(...)` (including `CAST`, `count`) | no | `46`, names the function |
| `IN` list / `BETWEEN` | yes (lowered to comparisons) | — |
| `LIKE`/`ILIKE`/`REGEXP` | no | `48`, names the operator |
| `IS NULL` / `IS NOT NULL` | no | `48` (no `Nullable` in W1) |
| `*` with a qualifier (`t.*`) | no | `48` |
| `FORMAT` values | `Native`, `RowBinary`, `CSV`, `TSV`, `JSONEachRow` | `48` for any other |

A refused clause always carries the clause name and the span; a refusal that only says
"unsupported" is a defect (FR-CH-024).

### 3.2 Type names

```ebnf
type-name = "UInt8" | "UInt16" | "UInt32" | "UInt64"
          | "Int8" | "Int16" | "Int32" | "Int64"
          | "Float64" | "String" | "Date" | "DateTime"
          | "FixedString" "(" integer ")" ;
```

Refused by name with `48` (never parsed as `String`): `Float32`, `Bool`, `UUID`, `Decimal*`,
`Enum8/16`, `IPv4/6`, `Date32`, `DateTime64`, `Nullable`, `LowCardinality`, `Array`, `Tuple`,
`Map`, `Nested`, `JSON`, `Variant`, `Dynamic`, `AggregateFunction`, `SimpleAggregateFunction`.
`FixedString(0)` and `FixedString(N > 65535)` are `36`; a non-integer argument is `62`.

## 4. AST types (`ast.rs`)

```rust
pub struct Span { pub start: u32, pub end: u32 }

pub struct Statement<T> { pub node: T, pub span: Span }

pub enum StatementKind {
    CreateTable(CreateTable),
    DropTable(DropTable),
    Insert(Insert),
    Select(Select),
}

pub struct QualifiedName { pub parts: Vec<Ident> } // len 1 or 2
pub struct Ident { pub name: String, pub quoted: bool, pub span: Span }

pub struct CreateTable {
    pub if_not_exists: bool,
    pub name: QualifiedName,
    pub columns: Vec<ColumnDef>,
    pub engine: EngineClause,
    pub partition_by: Option<PartitionExpr>,
    pub order_by: Vec<Ident>,
    pub primary_key: Option<Vec<Ident>>,
    pub settings: Vec<Setting>,
}

pub struct ColumnDef {
    pub name: Ident,
    pub ty: TypeName,
    pub default: Option<Literal>,
    pub comment: Option<String>,
}

pub enum TypeName {
    UInt8, UInt16, UInt32, UInt64,
    Int8, Int16, Int32, Int64,
    Float64, String, Date, DateTime,
    FixedString(u64),
}

pub enum PartitionExpr { ToYYYYMM(Ident), ToYYYYMMDD(Ident) }

pub struct Setting { pub name: Ident, pub value: Literal }

pub struct DropTable { pub if_exists: bool, pub name: QualifiedName, pub sync: bool }

pub struct Insert {
    pub table: QualifiedName,
    pub columns: Option<Vec<Ident>>,
    pub rows: Vec<Vec<Expr>>,
}

pub struct Select {
    pub projection: Vec<SelectItem>,
    pub from: QualifiedName,
    pub filter: Option<Expr>,
    pub order_by: Vec<OrderItem>,
    pub limit: Option<u64>,
    pub offset: Option<u64>,
    pub format: Option<Format>,
}

pub enum SelectItem { Wildcard, Column { name: Ident, alias: Option<Ident> } }

pub struct OrderItem { pub column: Ident, pub direction: Direction, pub nulls: NullsOrder }

pub enum Direction { Asc, Desc }
pub enum NullsOrder { Default, First, Last }

pub enum Format { Native, RowBinary, Csv, Tsv, JsonEachRow }

pub enum Expr {
    Literal(Literal),
    Column(QualifiedName),
    Unary { op: UnaryOp, expr: Box<Expr>, span: Span },
    Binary { op: BinaryOp, left: Box<Expr>, right: Box<Expr>, span: Span },
    Between { expr: Box<Expr>, low: Box<Expr>, high: Box<Expr>, negated: bool, span: Span },
    InList { expr: Box<Expr>, list: Vec<Expr>, negated: bool, span: Span },
}

pub enum UnaryOp { Neg, Not }
pub enum BinaryOp { Add, Sub, Mul, Div, Mod, Eq, NotEq, Lt, LtEq, Gt, GtEq, And, Or }

pub enum Literal {
    Integer(i128),          // sign already applied by sema when in range
    Float(f64),
    String(String),
    Date(i32),              // days since 1970-01-01
    DateTime(i64),          // seconds since epoch, UTC
    Null,                   // only valid in an IN list under W1 rules
}
```

`Literal::Integer` is `i128` so `UInt64::MAX` and `Int64::MIN` both round-trip before range
checking; `sema` narrows to the target domain and refuses overflow `36`.

## 5. Semantic analysis (`sema.rs`)

Input: `Statement` + `ColumnarTableInfo` (resolved by the caller through `ColumnarCatalog`) +
the current namespace/database. Output: `BoundStatement`:

```rust
pub struct BoundStatement {
    pub kind: BoundKind,
    pub table: ColumnarTableInfo,     // cloned descriptor, not a live handle
    pub referenced_columns: Vec<u16>, // ordinals, sorted, deduped
    pub format: Option<Format>,
}

pub enum BoundKind {
    CreateTable { info: ColumnarTableInfo },
    DropTable { if_exists: bool },
    Insert { columns: Vec<u16>, rows: Vec<Vec<BoundExpr>> },
    Select { projection: Vec<u16>, filter: Option<BoundExpr>, order: Vec<BoundOrder>,
             limit: Option<u64>, offset: u64 },
}

pub enum BoundExpr {
    Column(u16),
    Literal(LiteralValue), // typed, already fits the column domain
    Unary { .. }, Binary { .. }, Between { .. }, InList { .. },
}
```

Rules:

1. **Name resolution**: a column name resolves to exactly one ordinal. Ambiguity (a name that
   matches two columns, impossible in W1's flat schema, but kept for W2 aliases) is `47`. An
   unknown column is `47` with the name; an unknown table is `60`; an unknown database is `81`.
   Resolution never guesses by case-insensitive match; it lowercases only a keyword, never an
   identifier.
2. **Type checking**: comparison operands must share a comparable domain after allowed widening
   (`Int8→Int64`, `UInt8→UInt64`, `Int32→Int64`, `Float64` with numeric); a mismatch is `53` naming
   both types. Arithmetic yields the wider operand type; integer division by a literal zero is
   `36`; `Date`/`DateTime` compare only to their own literal kind (or a numeric epoch for
   `DateTime`, W2).
3. **Literal coercion**: an integer literal is checked against the target domain before lowering;
   out of range is `36` (not a wrap). `String` into `FixedString(N)` pads with zero bytes and
   refuses a longer value `36`. `Date` parses `YYYY-MM-DD` and refuses an out-of-range date `36`.
   `DateTime` parses `YYYY-MM-DD hh:mm:ss` (UTC) and refuses fractional seconds `48`.
4. **Projection**: `*` expands to all columns in descriptor order. A column may appear twice with
   different aliases; the result repeats it.
5. **`ORDER BY`**: only a column or an alias of a projected column. A column not in the projection
   is allowed (sort before project) and added to `referenced_columns`. Ordinals (`ORDER BY 1`) are
   `48` in W1. A `Float64` sort key is allowed and uses `f64::total_cmp` (in-memory only; it never
   becomes a part key, see §6 item 8).
6. **`LIMIT`**: must fit `u64`; `OFFSET` without `LIMIT` is `36`; a negative value is `62`.
7. **`INSERT` column list**: omitted columns must have a `DEFAULT`; otherwise `36` naming the
   column. Supplying the same column twice is `36`. A row length different from the list length is
   `62`.
8. **DDL**: duplicate column names `36`; `FixedString` length bounds `36`; `PARTITION BY` column
   must be `Date`/`DateTime` (`53` otherwise); neither `ORDER BY` nor `PRIMARY KEY` may name a
   `Float64` column (bytewise IEEE-754 has no total order for `NaN`/`-0.0`; refuse `36`); an empty
   `ORDER BY` is `62`.
9. **Settings**: W1 DDL accepts exactly one key, `index_granularity`, which must be
   `1..=1_048_576` (`36` otherwise). `storage_policy` and every other key are `36 BAD_ARGUMENTS`
   naming the key; a setting is never stored and silently ignored.
10. **Statement-level settings** (`spacestorage_read_consistency`) are parsed by `chsql` as a
    `SETTINGS` clause on `SELECT` only; a value outside `local|quorum|current_replica` is `36`.
    On `CREATE`, the same key sets the table default and is validated identically.

## 6. Errors

`ClickHouseError` is the only error type crossing the crate boundary:

```rust
pub struct ClickHouseError {
    pub code: u32,
    pub name: &'static str,      // e.g. "UNKNOWN_TABLE"
    pub message: String,         // no secrets, no SQL text beyond the identifier
    pub span: Option<Span>,
    pub nested: Vec<ClickHouseError>, // always empty in W1
}
```

Codes and names are fixed in `refusal.rs` and repeated in
[`contracts/wire-refusals.md`](contracts/wire-refusals.md) §2. A parser panic, an `unwrap` on user
input, or an error whose message is an internal `Debug` string is a defect (FR-CH-006).

## 7. Test obligations

1. Every token kind has a lexer test, including `''` escapes, backticks, `#` comments, and an
   unterminated string.
2. Every production has a positive parse test and at least one refusal test with the exact code.
3. A table-driven test asserts every row of §3.1 with its code and identifier.
4. `sema` tests cover overflow on each integer domain edge (`MIN`, `MAX`, `MAX+1`) and
   `FixedString(N)` padding/overflow.
5. AST→IR lowering tests live in `contracts/ir-lowering.md` §6 and run from `crates/chsql` against
   a fake `ColumnarCatalog`.
