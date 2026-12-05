# Contract — AST → `005` relational IR and planner/capability seam

**Feature**: `specs/025-clickhouse-analytics` | **W1** | **Date**: 2026-12-03

**Owners**: `crates/query` (IR, planner, traits, dispatch), `crates/chsql` (lowering),
`crates/columnar` (implementation).
**Normative for**: FR-CH-025–039, FR-CH-107/113/115/117/124 (W1 subset), constitution IV.
**Invariant**: there is exactly one planner, one IR and one executor. `columnar` implements the
capability; it does not plan.

## 1. Additive surface in `crates/query`

Nothing in this section changes an existing variant's meaning. Every item is `serde`-serializable
(`#[serde(default)]` where a field is new on an existing struct) and pure data (no handles).

### 1.1 `crates/query/src/request.rs`

```rust
pub enum LogicalRequest {
    // … Ddl, Point, Scan, Mutate, TypeOp, Object, KeyGet, KeyDelete, KeyScan,
    //    AdHocSql, TimeSeriesQuery, Join, Aggregate, … unchanged …
    /// One ClickHouse-compatible relational plan (`025` W1). The plan is pure
    /// data; execution is async and goes through `ColumnarOps`.
    Relational(Box<crate::relational::RelationalPlan>),
}
```

`Clone`, `PartialEq`, `Serialize`, `Deserialize` are preserved. Every `match` over
`LogicalRequest` in `crates/query`, `handler-clickhouse`, and conformance gains an explicit arm:
`request_datatype` returns `Some("columnar_table")` for a relational request (so tenancy quota
matching sees the right datatype), `request_usage` returns the plan's projected row estimate and
the literal bytes for an insert, `consumes_ops` is `true`.

### 1.2 `crates/query/src/relational.rs` (new)

```rust
pub const IR_VERSION: u16 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RelationalPlan {
    pub ir_version: u16,
    pub namespace: String,
    pub database: Option<String>,
    pub table: String,
    pub root: RelationalNode,
    pub read_consistency: ReadConsistency,
    pub settings: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RelationalNode {
    Scan(ScanNode),
    Values(ValuesNode),
    Filter(FilterNode),
    Project(ProjectNode),
    Sort(SortNode),
    Limit(LimitNode),
    Insert(InsertNode),
    Ddl(DdlNode),
    Explain(ExplainNode),
    Join(JoinNode),
    Aggregate(AggregateNode),
    Window(WindowNode),
    SetOp(SetOpNode),
}
```

The first eight are **constructed** in W1. `Explain` is also **parsed and constructed** in W1: it
delegates to its inner statement, and `EXPLAIN <refused statement>` returns the same code and
identifier as executing that statement. The last four (`Join`, `Aggregate`, `Window`, `SetOp`) are
**declared and refused** by lowering with `48` naming the construct. Declaring all of them at W0
fixes the wire/IR version and prevents a rename later.

```rust
pub struct ScanNode {
    pub source: TableSource,           // User { database, table } | System(SystemTable)
    pub projection: Vec<ColumnRef>,    // empty = all columns
    pub alias: Option<String>,
}

pub struct ValuesNode { pub rows: Vec<Vec<Expr>>, pub width: usize }

pub struct FilterNode { pub input: Box<RelationalNode>, pub predicate: Expr }

pub struct ProjectNode { pub input: Box<RelationalNode>, pub items: Vec<Projection> }

pub struct SortNode {
    pub input: Box<RelationalNode>,
    pub keys: Vec<SortKey>,
}

pub struct LimitNode {
    pub input: Box<RelationalNode>,
    pub limit: u64,
    pub offset: u64,
}

pub struct InsertNode {
    pub target: TableTarget,
    pub columns: Vec<ColumnRef>,       // resolved ordinals, in VALUES order
    pub input: Box<RelationalNode>,    // Values | Project(Scan) | Scan
}

pub struct DdlNode { pub op: DdlOp }

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum DdlOp {
    Create { info: ColumnarTableInfo },
    Drop { database: Option<String>, table: String, if_exists: bool },
}

pub struct ExplainNode { pub input: Box<RelationalNode>, pub kind: ExplainKind }
// ExplainKind::{Ast, Syntax, Plan, Pipeline, Estimate}. W1 parses EXPLAIN and delegates to `input`:
// the result/refusal must be byte-for-byte the same code and identifier as executing `input`
// without EXPLAIN. No EXPLAIN kind is itself refused in W1; rendering extra detail is W2.

// Declared-only nodes carry the minimum fields needed to keep the type honest:
pub struct JoinNode { pub left: Box<RelationalNode>, pub right: Box<RelationalNode>,
                      pub kind: JoinKind, pub on: Vec<(ColumnRef, ColumnRef)> }
pub struct AggregateNode { pub input: Box<RelationalNode>, pub group_by: Vec<Expr>,
                           pub aggregates: Vec<AggregateCall> }
pub struct WindowNode { pub input: Box<RelationalNode>, pub spec: WindowSpec }
pub struct SetOpNode { pub op: SetOpKind, pub inputs: Vec<RelationalNode> }
```

Expressions:

```rust
pub enum Expr {
    Column(ColumnRef),
    Literal(LiteralValue),
    Unary { op: UnaryOp, expr: Box<Expr> },
    Binary { op: BinaryOp, left: Box<Expr>, right: Box<Expr> },
    Between { expr: Box<Expr>, low: Box<Expr>, high: Box<Expr>, negated: bool },
    InList { expr: Box<Expr>, list: Vec<Expr>, negated: bool },
}

pub struct ColumnRef { pub relation: Option<String>, pub name: String, pub ordinal: u16 }

pub enum LiteralValue {
    UInt(u64), Int(i64), Float(f64), String(String),
    FixedString(Vec<u8>), Date(i32), DateTime(i64),
}
```

Supporting types referenced above:

```rust
pub struct Projection { pub expr: Expr, pub alias: Option<String> }
pub struct SortKey { pub expr: Expr, pub descending: bool }   // no NULLS ordering in W1 (no NULLs)
pub struct TableTarget { pub database: String, pub table: String } // resolved by sema, never empty
```

`LiteralValue::FixedString` is already zero-padded to the declared length, so the writer never
re-pads. `Null` is deliberately absent: W1 has no `Nullable`. `TableTarget.database` is the
session's current database when the statement omitted one, so the executor never re-resolves it.

### 1.3 `crates/query/src/columnar_ir.rs` (new)

```rust
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ColumnarTableInfo {
    pub table_id: Uuid,
    pub namespace: String,
    pub database: String,
    pub name: String,
    pub engine: String,                 // "MergeTree"
    pub columns: Vec<ColumnDef>,
    pub order_by: Vec<String>,
    pub primary_key: Vec<String>,
    pub partition_by: PartitionSpec,
    pub schema_version: u64,
    pub index_granularity: u32,
    pub settings: BTreeMap<String, String>,
    pub create_query: String,
    pub source: TableSource,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ColumnDef {
    pub name: String,
    pub ordinal: u16,
    pub domain: ValueDomain,            // additive W1 variants, see §1.5
    pub nullable: bool,                 // always false in W1
    pub default: Option<String>,        // canonical literal text
    pub comment: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PartitionSpec {
    None,
    ToYYYYMM { column: String },
    ToYYYYMMDD { column: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TableSource {
    User { database: String, table: String },
    System(SystemTable),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SystemTable { Tables, Columns, Parts, Merges }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReadConsistency { Local, Quorum, CurrentReplica }

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ColumnarPrune {
    pub table: String,
    pub partitions: Vec<String>,
    pub partition_pruned: bool,
    pub key_ranges: Vec<PredicateRange>,
    pub projected_columns: Vec<u16>,
    pub limit_hint: Option<u64>,
    pub read_columns: u16,
    pub source: TableSource,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PredicateRange {
    pub column: u16,
    pub lower: Option<Bound>,
    pub upper: Option<Bound>,
    pub lower_inclusive: bool,
    pub upper_inclusive: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Bound { pub domain: ValueDomain, pub encoded: Vec<u8> }
```

`ColumnarPrune.table` is the resolved table name; `source` tells the executor whether to read parts
or generate a system row set. `partition_pruned = false` with an empty `partitions` means "no
partition constraint", which is different from "every partition pruned away" (`partition_pruned =
true`, empty).

### 1.4 `crates/query/src/planner.rs`

```rust
pub enum EngineKind {
    // … unchanged …
    ColumnarScan,
    ColumnarInsert,
    ColumnarDdl,
}

pub struct PhysicalPlan {
    // … unchanged …
    #[serde(default)]
    pub columnar: Option<ColumnarPrune>,
}
```

- `plan()` calls `columnar_prune(&request)` before building tasks.
- Task selection: `Insert(_)` → `ColumnarInsert`; `Ddl(_)` → `ColumnarDdl`; every other root →
  `ColumnarScan` (including `Sort`/`Limit`/`Project`/`Filter` over `Scan`).
- `estimated_memory` for a scan = `projected_columns * index_granularity * width_estimate`; for a
  sort = `rows_estimate * key_width`, capped at the admitted limit. `sort` is **not** marked
  spillable in W1 (`plan_is_spillable` stays false for `ColumnarScan`), because W1 has no spill.
- `explain_text` renders the relational tree with the prune decision, so `EXPLAIN` cannot describe
  a different plan from the one executed (when W2 enables it).

### 1.5 `crates/types` additive changes

```rust
pub enum ValueDomain {
    // … existing variants unchanged …
    Int8, Int16, Uint8, Uint16, Uint32, Date, DateTime,
    FixedString { len: u32 },
}

pub enum L3Model {
    // … existing variants unchanged …
    ColumnarTable,
}
```

`L3Model::ColumnarTable.machine_name() == "columnar_table"`, `display_name() == "Columnar Table"`,
`parse("columnar_table" | "Columnar Table")` returns it, `schema_required() == true`,
`snapshot_capable() == true`, and it is **not** in `first_binary_creatable()`.

`register_columnar_extension()` inserts `columnar_table` and reuses the existing `mergetree` L0
descriptor from `timeseries_inventory` (registering it if absent). Baseline descriptor count and
`TypeCatalog::first_binary()` are byte-identical (asserted by the existing SC-008 test).

Every exhaustive `match` over `ValueDomain` gains explicit arms. Today there is exactly one outside
`crates/types`: `crates/timeseries/src/model/sample.rs:274-293` (`domain_name`). New arms:

```rust
ValueDomain::Int8 => "int8",
ValueDomain::Int16 => "int16",
ValueDomain::Uint8 => "uint8",
ValueDomain::Uint16 => "uint16",
ValueDomain::Uint32 => "uint32",
ValueDomain::Date => "date",
ValueDomain::DateTime => "datetime",
ValueDomain::FixedString { .. } => "fixed_string",
```

No `_ =>` arm is added anywhere; a wildcard would silently accept a future domain.

### 1.6 `crates/query/src/capability.rs`

```rust
pub trait ColumnarCatalog: Send + Sync {
    fn table_info(&self, namespace: &str, database: Option<&str>, table: &str)
        -> Result<ColumnarTableInfo, ExecError>;
    fn list_tables(&self, namespace: &str) -> Result<Vec<ColumnarTableInfo>, ExecError>;
    /// Resolve an INSERT target without exposing a live catalog lock.
    fn resolve_insert_target(&self, namespace: &str, database: Option<&str>, table: &str)
        -> Result<ColumnarTableInfo, ExecError> {
        self.table_info(namespace, database, table)
    }
}

pub trait ColumnarCapability: ColumnarCatalog {
    fn supports(&self, op: ColumnarOp) -> bool;
}

#[async_trait::async_trait]
pub trait ColumnarOps: ColumnarCapability {
    async fn execute(&self, ctx: ColumnarExec<'_>) -> Result<ColumnarResult, ExecError>;
    /// The one node-wide budget the merge scheduler and every statement share.
    fn admission(&self) -> &crate::admission::AdmissionController;
}

pub type SharedColumnarOps = Arc<dyn ColumnarOps>;

pub struct ColumnarExec<'a> {
    pub namespace: &'a str,
    pub session: &'a str,
    pub protocol: &'a str,
    pub plan: &'a RelationalPlan,
    pub prune: Option<&'a ColumnarPrune>,
    pub options: &'a QueryOptions,
    pub cancel: &'a CancelToken,
    pub protocol_format: Option<OutputFormat>,
}

pub enum ColumnarOp { Scan, Insert, Ddl, System }
```

`OutputFormat` lives in `columnar_ir.rs` (wire-agnostic names): `Native`, `RowBinary`, `Csv`,
`Tsv`, `JsonEachRow`. It is a hint for the handler's encoder; the executor never branches on it.

`ColumnarResult` is the typed hand-off used by format encoders:

```rust
pub struct ColumnarResult {
    pub schema: Vec<ColumnMeta>,     // name, domain, nullable
    pub batches: Vec<ColumnBatch>,   // at most one batch per granule in W1
    pub tag: String,                 // e.g. "INSERT 3", "CREATE TABLE"
    pub rows: u64,
}
pub struct ColumnMeta { pub name: String, pub domain: ValueDomain, pub nullable: bool }
pub struct ColumnBatch { pub rows: u32, pub columns: Vec<EncodedColumn> }
pub struct EncodedColumn { pub ordinal: u16, pub domain: ValueDomain,
                           pub plain: Vec<u8>, pub nulls: Option<Vec<u8>> }
```

The handler converts `ColumnarResult` to `QueryResult` only for the legacy `ClickHouseReply::Rows`
path; the format paths consume `ColumnarResult` directly.

### 1.7 `crates/query/src/engine.rs`

New fields and methods:

```rust
pub struct PlannerEngine {
    // … existing fields unchanged …
    columnar: Option<SharedColumnarOps>,
}

pub fn with_columnar_capability(mut self, columnar: SharedColumnarOps) -> Self
pub fn with_shared_admission(mut self, admission: AdmissionController) -> Self

pub async fn execute_relational(
    &self,
    namespace: &str, session: &str, protocol: &str,
    plan: crate::relational::RelationalPlan,
    options: QueryOptions, cancel: CancelToken,
) -> Result<QueryResult, ExecError>;

pub async fn execute_relational_typed(   // used by the CH handler / format path
    &self,
    namespace: &str, session: &str, protocol: &str,
    plan: crate::relational::RelationalPlan,
    options: QueryOptions, cancel: CancelToken,
    format: Option<OutputFormat>,
) -> Result<ColumnarResult, ExecError>;
```

`execute_blocking` and `LocalEngine::execute` return
`ExecError::NotSupported("relational:execute_async")` for `LogicalRequest::Relational`; a relational
request on the sync path is a wiring bug, never a silently different execution.

Shared sequence extraction (one implementation, two callers):

```rust
struct Prepared {
    rec: ExecutionRecord,
    plan: PhysicalPlan,
    token: AdmissionToken,
    quota_hold: Option<(Uuid, Vec<(QuotaSpec, u64)>)>,
}

fn prepare(&self, namespace: &str, request: &LogicalRequest, options: &QueryOptions)
    -> Result<Prepared, ExecError>;
fn finish(&self, rec: ExecutionRecord, result: &Result<QueryResult, ExecError>);
```

`prepare` performs, in the existing order (`crates/query/src/engine.rs:258-420`): plan →
`request_datatype`/`authorize_consuming` → quota `admit` → `schedule::schedule` → deadline check.
It returns the `PhysicalPlan` it already computed, and the relational caller uses that plan's
`columnar` prune — the request is planned exactly once per statement. `finish` sets the stage, pushes
the record, and releases the quota hold on error. No behaviour changes for existing requests; the
refactor is covered by the existing engine tests.

## 2. Lowering table (W1)

`chsql::lower::lower(bound) -> RelationalPlan`. The root is built bottom-up; nodes with nothing to
do are still present where they carry semantics (`Project` is always present, `Filter`/`Sort`/
`Limit` only when the clause exists).

| AST | IR |
|---|---|
| `SELECT a, b FROM t` | `Project{ items: [a,b], input: Scan{source: User{t}, projection: [a,b]} }` |
| `SELECT * FROM t` | `Project{ items: all ordinals, input: Scan{projection: []} }` |
| `SELECT … WHERE p` | `Project{ input: Filter{ predicate: lower(p), input: Scan } }` |
| `SELECT … ORDER BY k` | `Limit? → Sort{ keys, input: Project{ Filter? Scan } }` |
| `SELECT … LIMIT n OFFSET m` | `Limit{ limit: n, offset: m, input: … }` |
| `SELECT … FORMAT f` | format is **not** an IR node; carried in `BoundStatement.format` → `ColumnarExec.protocol_format` |
| `EXPLAIN s` | `Explain{ input: lower(s), kind }`; evaluated by delegating to `input` (same result or same refusal as `s`) |
| `INSERT INTO t (a,b) VALUES (…)` | `Insert{ target: t, columns: [a,b], input: Values{ rows, width: 2 } }` |
| `INSERT INTO t SELECT a FROM t` | `Insert{ columns: all, input: Project{ Scan{t} } }` |
| `CREATE TABLE …` | `Ddl{ Create{ info } }` |
| `DROP TABLE …` | `Ddl{ Drop{ … } }` |
| `x BETWEEN a AND b` | `Binary(And, Binary(GtEq, x, a), Binary(LtEq, x, b))` (`negated` wraps in `Not`) |
| `x IN (a, b)` | `Binary(Or, Binary(Eq, x, a), Binary(Eq, x, b))` (`NOT IN` wraps in `Not`) |
| `SELECT` from `system.parts` | `Scan{ source: System(Parts) }` |

`Scan.projection` is the set of columns the whole statement references, sorted by ordinal. The
executor decodes exactly those columns; `ColumnarPrune.projected_columns` repeats the decision so a
plan can be inspected without the original statement.

`EXPLAIN` changes no semantics: lowering builds `Explain{input}` and evaluation returns `input`'s
result or refusal unchanged. If `lower(input)` fails (e.g. a `JOIN`), that error is returned before
an `Explain` node is built, so `EXPLAIN <refused statement>` reports the same code and identifier as
executing it.

`ORDER BY` on a column not projected: the `Scan` includes it, `Sort` runs before the final
`Project`, and the output drops it. This is the one place where operator order is not the textual
order; it is fixed in lowering, not chosen by the executor.

## 3. Pruning analysis (`columnar_ir::analyze`)

Single pass over `root`, given the descriptor:

1. `Scan` → set `table`, `source`, `projected_columns` (union of referenced ordinals; empty
   projection means all columns, which W1 materializes as every ordinal).
2. `Filter` → split the predicate on `AND`. For each conjunct that is
   `ColumnRef cmp Literal`, if the column is in the `ORDER BY` **prefix** (position `i` such that
   all earlier key columns have equality bounds), add a `PredicateRange` with the encoded literal.
   If the column is the `PARTITION BY` column, map the bound to `partitions` using the same
   `toYYYYMM`/`toYYYYMMDD` function; a non-comparable predicate leaves `partition_pruned = false`.
3. `Limit` → `limit_hint = limit + offset` when the input has no `Filter` that removes rows;
   otherwise still set it but the executor must not stop early before filtering.
4. `Insert`/`Ddl` → prune is `None`; the physical plan task is `ColumnarInsert`/`ColumnarDdl`.
5. A `RelationalNode` variant that W1 declares but does not implement → `ExecError::NotSupported`
   naming the node (defence in depth; lowering already refused it).

Encoding for `Bound` uses the same order-preserving form as the part key index
(`contracts/part-format.md` §4), so the executor compares bytes directly.

`ReadConsistency::Quorum` on a W1 table is satisfied by the single durable replica; `CurrentReplica`
is identical to `Local`. If a descriptor ever reports `replicas > 1` (never in W1), `Quorum` is
`159` before any read. Unknown setting values were already refused `36` by `chsql`.

## 4. Engine dispatch

### 4.1 Async relational path

```text
handler-clickhouse (feature `clickhouse`)
  └── chsql_bridge::execute(session, sql)
        ├── chsql::parse → AST
        ├── ColumnarOps::table_info (via session.columnar) → descriptor
        ├── chsql::sema::bind → BoundStatement
        ├── chsql::lower::lower → RelationalPlan
        └── PlannerEngine::execute_relational_typed(…, format)
              ├── prepare()  (plan + tenancy + authz + quota + schedule; one code path)
              │     └── planner::plan(LogicalRequest::Relational(plan)) → Prepared.plan.columnar
              ├── self.columnar.execute(ColumnarExec { prune: prepared.plan.columnar, … })
              │     // no second planner::plan call; awaits durability/decode
              └── finish()  (record, quota release)
```

The `PlannerEngine` is constructed once per session and injected with the shared admission
controller and the `SharedColumnarOps`; it is **not** constructed per statement
(`crates/handler-clickhouse/src/dispatch.rs:182-189` currently does that, and this contract replaces
it for ClickHouse statements).

### 4.2 Sync path

`execute_blocking` keeps serving `022` requests unchanged. A `Relational` request reaching it is a
bug: `NotSupported("relational:execute_async")`. `LocalEngine` does the same so no unit test
accidentally exercises a second executor.

### 4.3 Capability missing

If `self.columnar` is `None`, a relational request is refused
`ExecError::NotSupportedByType { ty: "columnar_table", op }`. This is the honest state when the
`clickhouse` feature is off but a caller constructed a relational plan (tests only).

## 5. Exact additive symbol list

| Crate | Item | Kind |
|---|---|---|
| `query` | `LogicalRequest::Relational` | enum variant |
| `query` | `relational::{IR_VERSION, RelationalPlan, RelationalNode, ScanNode, ValuesNode, FilterNode, ProjectNode, SortNode, LimitNode, InsertNode, DdlNode, DdlOp, ExplainNode, ExplainKind, JoinNode, AggregateNode, WindowNode, SetOpNode, Expr, UnaryOp, BinaryOp, ColumnRef, LiteralValue, Projection, SortKey, TableTarget}` | new module |
| `query` | `columnar_ir::{ColumnarTableInfo, ColumnDef, PartitionSpec, TableSource, SystemTable, ReadConsistency, ColumnarPrune, PredicateRange, Bound, OutputFormat, analyze}` | new module |
| `query` | `planner::EngineKind::{ColumnarScan, ColumnarInsert, ColumnarDdl}`, `PhysicalPlan.columnar`, `planner::columnar_prune` | additive |
| `query` | `capability::{ColumnarCatalog, ColumnarCapability, ColumnarOps, SharedColumnarOps, ColumnarExec, ColumnarOp, ColumnarResult, ColumnMeta, ColumnBatch, EncodedColumn}` | new items |
| `query` | `engine::PlannerEngine::{columnar, with_columnar_capability, with_shared_admission, execute_relational, execute_relational_typed}`, private `prepare`/`finish` | additive |
| `types` | `L3Model::ColumnarTable`; `ValueDomain::{Int8, Int16, Uint8, Uint16, Uint32, Date, DateTime, FixedString}`; `columnar_inventory::{COLUMNAR_TABLE_TYPE, columnar_descriptor, columnar_operations}`; `ContainerCatalog::register_columnar_extension` | additive |
| `chsql` | `parse`, `sema::bind`, `lower::lower`, `ClickHouseError` | new crate |

## 6. Test obligations

1. `crates/query` unit tests: every new `match` arm compiles; a `Relational` request through
   `execute_blocking` returns `NotSupported`; `prepare` is exercised by one existing and one
   relational test with the same admission result.
2. `crates/chsql` lowering tests: one per row of §2, asserting the exact node tree (not a rendered
   string) and that `analyze` yields the expected `ColumnarPrune` for a table with
   `ORDER BY (d, id)` and `WHERE d >= '2026-01-01'`.
3. `crates/query` planning test: `PhysicalPlan.columnar` survives serde round-trip and an old
   serialized plan without the field parses (default `None`).
4. `crates/columnar` never depends on `chsql`; a `cargo tree` assertion in conformance checks the
   direction (`columnar -> query`, not the reverse).
