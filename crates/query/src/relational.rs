//! The one relational IR (`025` additive surface over the `005` planner).
//!
//! Pure data: no handles, no closures, no live catalog. Every node is
//! serializable so an old plan can be inspected and a new field can be added
//! with `#[serde(default)]`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::columnar_ir::ReadConsistency;
use crate::request::JoinKind;
use spacestorage_types::ValueDomain;

pub const IR_VERSION: u16 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RelationalPlan {
    pub ir_version: u16,
    pub namespace: String,
    pub database: Option<String>,
    pub table: String,
    pub root: RelationalNode,
    pub read_consistency: ReadConsistency,
    #[serde(default)]
    pub settings: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RelationalNode {
    Scan(ScanNode),
    Values(ValuesNode),
    /// A safe table function (`025` `T172`, `FR-CH-180`): `numbers`,
    /// `numbers_mt`, `values`, `generateRandom`. The executor produces the rows
    /// under `spacestorage_max_table_function_rows`; the node is self-contained
    /// and never resolves a catalog table.
    TableFunction(TableFunctionNode),
    Filter(FilterNode),
    /// `[LEFT] ARRAY JOIN …` (`T151`), inserted after `PREWHERE` and before
    /// `WHERE` so the join expands the already-pre-filtered rows.
    ArrayJoin(ArrayJoinNode),
    Project(ProjectNode),
    Sort(SortNode),
    Limit(LimitNode),
    Insert(InsertNode),
    Ddl(DdlNode),
    Explain(ExplainNode),
    /// Declared at W0, refused `48` by lowering until a later wave implements it.
    Join(JoinNode),
    Aggregate(AggregateNode),
    Window(WindowNode),
    SetOp(SetOpNode),
    /// A catalog statement (`DESCRIBE`, `SHOW …`, `EXISTS`) whose rows were
    /// computed by the front end from live catalog state. The executor encodes
    /// exactly these rows; it never synthesizes a catalog row of its own.
    Catalog(CatalogNode),
    /// `Distributed(cluster, db, table[, key])` (`025` W4, `FR-CH-101/125`): a
    /// coordinator fragment plus one shard fragment per shard, all in this IR.
    /// The executor fans the fragments out over `crates/internode` and merges
    /// their results; the node never reads a local table itself.
    Distributed(crate::distributed::DistributedNode),
}

/// Which catalog statement produced a [`CatalogNode`]'s rows. Kept in the IR so
/// `EXPLAIN` can name the statement without re-parsing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CatalogStatement {
    Describe,
    ShowTables,
    ShowColumns,
    ShowCreateTable,
    ShowDatabases,
    ShowSettings,
    Exists,
}

/// A pre-materialised catalog result. `columns` fixes the output schema and
/// `rows` are the live catalog rows; `EXISTS` and `SHOW SETTINGS` may start with
/// no rows and be filled by the engine from live state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatalogNode {
    pub statement: CatalogStatement,
    /// `(name, domain)` in result order; nullable is always false.
    pub columns: Vec<(String, spacestorage_types::ValueDomain)>,
    pub rows: Vec<Vec<LiteralValue>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScanNode {
    pub source: TableSource,
    /// Empty means every column.
    #[serde(default)]
    pub projection: Vec<ColumnRef>,
    pub alias: Option<String>,
    /// `FROM t FINAL` (`FR-CH-119`). For the only engine that exists
    /// (`MergeTree`) the final state is the merged part view in table
    /// `ORDER BY` order; `Replacing`/`Collapsing` semantics are owned by, and
    /// still refused by, `T157`.
    #[serde(default)]
    pub final_state: bool,
    /// Predicates the optimizer pushed into the scan (`FR-CH-029/113`). They are
    /// applied after decode, before the granule counters are reported.
    #[serde(default)]
    pub predicates: Vec<Expr>,
    /// `SELECT … SAMPLE n|fraction` over the table's declared sampling key
    /// (`FR-CH-118`). The threshold is a `u64` hash bound so an integer sample
    /// (`k`) and a fraction (`p`) share one deterministic rule.
    #[serde(default)]
    pub sample: Option<SampleSpec>,
}

/// `SAMPLE` on a `Scan`: keep a row when the FNV-1a-64 hash of the declared
/// sampling column is below `threshold`. `threshold` is `p * 2^64` for a
/// fraction or the integer sample value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SampleSpec {
    pub column: ColumnRef,
    pub threshold: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ValuesNode {
    pub rows: Vec<Vec<Expr>>,
    pub width: usize,
}

/// `FROM numbers(…)`, `FROM values(…)`, `FROM generateRandom(…)` (`T172`,
/// `FR-CH-180`). `args` and `rows` are already typed: the binder parsed the
/// type spec and coerced the literals, so the executor only generates values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TableFunctionNode {
    /// Canonical registry spelling (`numbers`, `numbers_mt`, `values`,
    /// `generateRandom`).
    pub function: String,
    /// The declared output columns, `(name, domain)`, in order.
    pub columns: Vec<(String, ValueDomain)>,
    /// `numbers`: `[start, count, step]`; `generateRandom`: `[count]`.
    pub args: Vec<LiteralValue>,
    /// `values`: the already-coerced rows; empty for a generator.
    #[serde(default)]
    pub rows: Vec<Vec<LiteralValue>>,
    pub alias: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FilterNode {
    pub input: Box<RelationalNode>,
    pub predicate: Expr,
}

/// One expanded array: `expr` is evaluated per input row, `target` is the input
/// column whose array value the element replaces, and `alias`/`alias_name`
/// append an extra element column (`T151`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArrayJoinItem {
    pub expr: Expr,
    pub element_domain: spacestorage_types::ValueDomain,
    #[serde(default)]
    pub target: Option<u16>,
    #[serde(default)]
    pub alias: Option<u16>,
    #[serde(default)]
    pub alias_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArrayJoinNode {
    pub input: Box<RelationalNode>,
    /// `LEFT ARRAY JOIN`: an empty array yields one default row.
    #[serde(default)]
    pub left: bool,
    pub items: Vec<ArrayJoinItem>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProjectNode {
    pub input: Box<RelationalNode>,
    pub items: Vec<Projection>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SortNode {
    pub input: Box<RelationalNode>,
    pub keys: Vec<SortKey>,
    /// `ORDER BY … LIMIT n`: the top-N is applied by the sort itself. `None`
    /// keeps every row.
    #[serde(default)]
    pub limit: Option<u64>,
    #[serde(default)]
    pub offset: u64,
    /// `LIMIT … WITH TIES`: keep every row that ties the last kept row on the
    /// sort keys (FR-CH-117).
    #[serde(default)]
    pub with_ties: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LimitNode {
    pub input: Box<RelationalNode>,
    pub limit: u64,
    pub offset: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InsertNode {
    pub target: TableTarget,
    pub columns: Vec<ColumnRef>,
    pub input: Box<RelationalNode>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DdlNode {
    /// `ON CLUSTER <name>` (`FR-CH-020/135`): a coordinator directive, not part
    /// of the stored table definition. The handler bridge fills it after
    /// lowering; a shard plan always carries `None`.
    #[serde(default)]
    pub on_cluster: Option<String>,
    pub op: DdlOp,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum DdlOp {
    Create {
        info: crate::columnar_ir::ColumnarTableInfo,
        #[serde(default)]
        if_not_exists: bool,
    },
    Drop {
        database: Option<String>,
        table: String,
        if_exists: bool,
    },
    /// `TRUNCATE TABLE [IF EXISTS] t` (`FR-CH-016`): the table stays live and
    /// empty; one durable manifest generation lists zero parts.
    Truncate {
        database: Option<String>,
        table: String,
        if_exists: bool,
    },
    /// `ALTER TABLE … UPDATE|DELETE|MATERIALIZE TTL` (`FR-CH-080/081/082`).
    Alter {
        info: crate::columnar_ir::ColumnarTableInfo,
        commands: Vec<AlterOp>,
    },
    /// `RENAME TABLE a TO b [, …]` (`FR-CH-016/249`): one catalog write, so no
    /// reader can see a half-renamed set.
    RenameTables {
        pairs: Vec<RenameTableOp>,
    },
    /// `EXCHANGE TABLES a AND b` (`FR-CH-016/249`): both names stay occupied.
    ExchangeTables {
        first: TableIdentity,
        second: TableIdentity,
    },
    /// `CREATE [OR REPLACE] VIEW … AS SELECT …` (`025` W5 `FR-CH-155`): the
    /// descriptor carries the canonical query text and security model; the
    /// executor persists it as an ordinary catalog object with no parts.
    CreateView {
        info: crate::columnar_ir::ColumnarTableInfo,
        #[serde(default)]
        if_not_exists: bool,
        #[serde(default)]
        or_replace: bool,
    },
    /// `CREATE MATERIALIZED VIEW … TO target AS SELECT …` (`025` W5
    /// `FR-CH-156/158`): the trigger query is lowered once at `CREATE` and the
    /// insert path executes it over each source block.
    CreateMaterializedView {
        info: crate::columnar_ir::ColumnarTableInfo,
        /// `db.table` of the single source whose insert triggers this view.
        source: String,
        /// `db.table` the derived rows are written to.
        target: String,
        /// The lowered trigger `SELECT` root, stored in the descriptor.
        select: Box<RelationalNode>,
        #[serde(default)]
        if_not_exists: bool,
        #[serde(default)]
        or_replace: bool,
    },
    /// `CREATE DICTIONARY …` (`025` W5 `FR-CH-159`): the definition is already
    /// validated and stored on the descriptor. The executor loads the snapshot
    /// from the source table and publishes it as the dictionary's own part.
    CreateDictionary {
        info: crate::columnar_ir::ColumnarTableInfo,
        #[serde(default)]
        if_not_exists: bool,
    },
    /// `SYSTEM RELOAD DICTIONARY db.name` (`025` W5 `FR-CH-159/163`): one
    /// durable refresh attempt on the scheduler's path.
    ReloadDictionary {
        database: Option<String>,
        table: String,
    },
    /// `CREATE INDEX name ON t (column) TYPE <type> GRANULARITY n` (`025` W5
    /// `FR-CH-083`). The executor parses the declared type and refuses one the
    /// read path does not consult, then builds the sidecar for every live part.
    CreateIndex {
        database: Option<String>,
        table: String,
        name: String,
        column: u16,
        index_type: String,
        granularity: u32,
        #[serde(default)]
        if_not_exists: bool,
    },
}

/// `(database, table, table_id)` of a table named by a DDL statement. The id is
/// the durable identity; the names are what the statement writes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableIdentity {
    pub database: String,
    pub table: String,
    pub table_id: uuid::Uuid,
}

/// One `from TO to` arm of `RENAME TABLE`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenameTableOp {
    pub from: TableIdentity,
    pub to: TableIdentity,
}

/// One partition addressed by `ALTER TABLE … PARTITION` (`FR-CH-085/249`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartitionRef {
    /// The key text as written (a partition-key literal) or the raw id.
    pub text: String,
    /// `PARTITION ID`: use `text` verbatim instead of deriving it from the key.
    pub by_id: bool,
}

/// Where `MOVE PARTITION` sends the parts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PartitionDestination {
    Table(crate::columnar_ir::ColumnarTableInfo),
}

/// One lowered `ALTER TABLE` command. `T155` executes these as durable,
/// resumable mutations; `T156` treats `MaterializeTtl` as an immediate TTL pass.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AlterOp {
    Update {
        /// `(target column, new value expression)` pairs, in command order.
        assignments: Vec<(ColumnRef, Expr)>,
        /// The `PARTITION BY` value selected by `IN PARTITION`, if any.
        #[serde(default)]
        partition: Option<String>,
        /// `WHERE` predicate; `None` updates every row of the selected parts.
        #[serde(default)]
        predicate: Option<Expr>,
    },
    Delete {
        #[serde(default)]
        partition: Option<String>,
        predicate: Expr,
    },
    MaterializeTtl,
    /// `MOVE PARTITION … TO TABLE …` (`FR-CH-016/249`).
    MovePartition {
        partition: PartitionRef,
        destination: PartitionDestination,
    },
    /// `DETACH PARTITION` (`FR-CH-085`).
    DetachPartition { partition: PartitionRef },
    /// `DROP PARTITION` (`FR-CH-085`): remove the partition and delete its files.
    DropPartition { partition: PartitionRef },
    /// `ATTACH PARTITION` (`FR-CH-085`).
    AttachPartition { partition: PartitionRef },
    /// `REPLACE PARTITION … FROM …` (`FR-CH-085`).
    ReplacePartition {
        partition: PartitionRef,
        source: crate::columnar_ir::ColumnarTableInfo,
    },
    /// `FETCH PARTITION … FROM …` (`FR-CH-085`).
    FetchPartition {
        partition: PartitionRef,
        source: crate::columnar_ir::ColumnarTableInfo,
    },
    /// `MODIFY COLUMN <name> <type> [CODEC(...)]` (`FR-CH-062`, `T174`):
    /// `from` is the old declared domain and `to` the new one. The executor
    /// converts every stored value. `codec` is the effective declared chain
    /// after the statement: `None` keeps the existing codec, `Some` replaces it.
    ModifyColumn {
        column: ColumnRef,
        from: ValueDomain,
        to: ValueDomain,
        #[serde(default)]
        codec: Option<String>,
    },
    /// `ADD|DROP|MATERIALIZE|CLEAR PROJECTION <name>` (`025` W5 `T200`,
    /// `FR-CH-084`). `Add` carries the validated definition; `Drop` removes it,
    /// `Materialize` builds every live base part, and `Clear` drops the stored
    /// projection parts while keeping the declaration.
    Projection {
        action: ProjectionOp,
        name: String,
        #[serde(default)]
        def: Option<crate::columnar_ir::ProjectionDef>,
    },
}

/// The projection lifecycle action carried by [`AlterOp::Projection`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProjectionOp {
    Add,
    Drop,
    Materialize,
    Clear,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExplainNode {
    pub input: Box<RelationalNode>,
    pub kind: ExplainKind,
    /// `EXPLAIN AST` text rendered from the parsed AST by `chsql` (`T154`).
    #[serde(default)]
    pub ast: Option<String>,
    /// `EXPLAIN SYNTAX` text rendered from the parsed AST by `chsql` (`T154`).
    #[serde(default)]
    pub syntax: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExplainKind {
    Ast,
    Syntax,
    Plan,
    Pipeline,
    Estimate,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JoinNode {
    pub left: Box<RelationalNode>,
    pub right: Box<RelationalNode>,
    pub kind: JoinKind,
    /// Equi-join key pairs: (left output position, right output position).
    #[serde(default)]
    pub on: Vec<(ColumnRef, ColumnRef)>,
    /// `GLOBAL` join. One node is one namespace, so the flag is carried and the
    /// executor treats it as the local form; a distributed coordinator (W4)
    /// consumes the same flag without re-parsing SQL.
    #[serde(default)]
    pub global: bool,
    /// The non-equality remainder of an `ON` clause (`ASOF` ordering, or a
    /// residual predicate). `None` means the equality keys are the whole
    /// condition.
    #[serde(default)]
    pub residual: Option<Expr>,
    /// For `ASOF`: the left/right positions of the ordered key and whether the
    /// right row must precede the left one (`a.t >= b.t`, the ClickHouse form).
    #[serde(default)]
    pub asof: Option<(ColumnRef, ColumnRef)>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AggregateNode {
    pub input: Box<RelationalNode>,
    /// Group-key expressions evaluated over the input rows. Empty means one
    /// global group.
    pub group_by: Vec<Expr>,
    pub aggregates: Vec<AggregateCall>,
    /// Output projection, in SELECT order. Group keys are `Expr::GroupKey(i)`
    /// and aggregate results `Expr::AggregateRef(i)`; literals and arithmetic
    /// compose over those.
    #[serde(default)]
    pub outputs: Vec<Projection>,
    #[serde(default)]
    pub having: Option<Expr>,
    /// `GROUP BY … WITH ROLLUP/CUBE` (`FR-CH-007`).
    #[serde(default)]
    pub sets: GroupSets,
    /// `GROUP BY … WITH TOTALS`: one extra row over every input row.
    #[serde(default)]
    pub with_totals: bool,
    /// `SELECT DISTINCT`: deduplicate the projected rows after aggregation.
    #[serde(default)]
    pub distinct: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum GroupSets {
    #[default]
    None,
    Rollup,
    Cube,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AggregateCall {
    /// The ClickHouse function spelling as written (`sum`, `uniqExact`, …).
    pub function: String,
    #[serde(default)]
    pub args: Vec<Expr>,
    #[serde(default)]
    pub distinct: bool,
    #[serde(default)]
    pub alias: Option<String>,
    /// Optional `groupArray(N)` cap (`T143`).
    #[serde(default)]
    pub limit: Option<u64>,
    /// `025` W4 `T180`: emit the accumulator's aggregate-state literal instead
    /// of the finished value. The coordinator sets this on every shard-side
    /// aggregate so the two-stage merge ships states, not already-lost values.
    #[serde(default)]
    pub output_state: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowNode {
    pub input: Box<RelationalNode>,
    /// One entry per window function occurrence; each carries its own
    /// `PARTITION BY`/`ORDER BY`/frame (`FR-CH-011/122/179`).
    pub calls: Vec<WindowCall>,
    /// Output projection in SELECT order. Window results are
    /// `Expr::WindowRef(i)`.
    #[serde(default)]
    pub outputs: Vec<Projection>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowCall {
    /// The canonical spelling (`row_number`, `sum`, …).
    pub function: String,
    #[serde(default)]
    pub args: Vec<Expr>,
    #[serde(default)]
    pub partition_by: Vec<Expr>,
    #[serde(default)]
    pub order_by: Vec<SortKey>,
    pub frame: WindowFrame,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowFrame {
    pub kind: FrameKind,
    pub start: FrameBound,
    pub end: FrameBound,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FrameKind {
    Rows,
    /// Must be a peer boundary (`UNBOUNDED PRECEDING`/`CURRENT ROW`/
    /// `UNBOUNDED FOLLOWING`); a numeric `RANGE` offset is refused `48`.
    Range,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FrameBound {
    UnboundedPreceding,
    Preceding(u64),
    CurrentRow,
    Following(u64),
    UnboundedFollowing,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetOpNode {
    pub op: SetOpKind,
    pub inputs: Vec<RelationalNode>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SetOpKind {
    Union,
    UnionAll,
    Intersect,
    Except,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Expr {
    Column(ColumnRef),
    Literal(LiteralValue),
    /// The `i`-th group key of an [`AggregateNode`] output row.
    GroupKey(u16),
    /// The `i`-th aggregate result of an [`AggregateNode`] output row.
    AggregateRef(u16),
    /// The `i`-th window result of a [`WindowNode`] output row.
    WindowRef(u16),
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    /// `CAST(x AS T)`, `x::T`, `accurateCast(x, 'T')` (`025` FR-CH-057).
    /// The target domain is the exact declared type; `mode` selects the
    /// ClickHouse error/`NULL` behaviour.
    Cast {
        expr: Box<Expr>,
        domain: spacestorage_types::ValueDomain,
        mode: CastMode,
    },
    /// A resolved scalar function call (`025` T172). `function` is the
    /// canonical registry spelling and `domain` the registry-declared result
    /// type, so the executor never re-infers it.
    Call {
        function: String,
        args: Vec<Expr>,
        domain: spacestorage_types::ValueDomain,
    },
    Binary {
        op: BinaryOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Between {
        expr: Box<Expr>,
        low: Box<Expr>,
        high: Box<Expr>,
        negated: bool,
    },
    InList {
        expr: Box<Expr>,
        list: Vec<Expr>,
        negated: bool,
    },
    /// A decorrelated scalar subquery: executed once, then substituted with its
    /// single value (`FR-CH-030/123`, `T148`).
    ScalarSubquery(Box<RelationalNode>),
    /// `EXISTS (SELECT …)` / `NOT EXISTS`: executed once; no correlation means
    /// the answer is constant for the statement.
    Exists {
        subquery: Box<RelationalNode>,
        negated: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnaryOp {
    Neg,
    Not,
}

/// The explicit-cast variants ClickHouse distinguishes (`025` FR-CH-057).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CastMode {
    /// `CAST(x AS T)` / `x::T`: a value that does not fit is a named error.
    Cast,
    /// `accurateCast(x, 'T')`: a value that does not fit is a named error.
    Accurate,
    /// `accurateCastOrNull(x, 'T')`: a value that does not fit is `NULL`.
    AccurateOrNull,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    And,
    Or,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnRef {
    pub relation: Option<String>,
    pub name: String,
    pub ordinal: u16,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum LiteralValue {
    UInt(u64),
    Int(i64),
    Float(f64),
    String(String),
    /// Already zero-padded to the declared length.
    FixedString(Vec<u8>),
    /// Days since 1970-01-01.
    Date(i32),
    /// Seconds since the Unix epoch, UTC.
    DateTime(i64),
    /// `025` W3 additive scalar literals (`FR-CH-041`–`046`). Each variant is
    /// the real typed value of its `ValueDomain`; there is no string fallback.
    UInt128(u128),
    Int128(i128),
    UInt256(spacestorage_types::Uint256),
    Int256(spacestorage_types::Int256),
    Float32(f32),
    Bool(bool),
    /// Canonical 16-byte UUID.
    Uuid([u8; 16]),
    /// Network-order IPv4 address.
    Ipv4(u32),
    /// Canonical 16-byte IPv6 address.
    Ipv6([u8; 16]),
    /// Days since 1970-01-01 (`Date32`).
    Date32(i32),
    /// Scaled UTC instant at `10^-precision` seconds.
    DateTime64 { ticks: i64, precision: u8 },
    /// Decimal coefficient plus its declared precision/scale.
    Decimal(spacestorage_types::DecimalValue),
    /// Enum numeric value plus its declared name.
    Enum { value: i16, name: String },
    /// `Point`: longitude/latitude (or x/y) pair.
    Point([f64; 2]),
    Ring(Vec<[f64; 2]>),
    Polygon(Vec<Vec<[f64; 2]>>),
    MultiPolygon(Vec<Vec<Vec<[f64; 2]>>>),
    /// A real SQL `NULL` (`025` FR-CH-047). It only exists for a `Nullable(T)`
    /// column; a non-nullable domain refuses it with a named error rather than
    /// coercing to an empty string or zero value.
    Null,
    /// `Array(T)` (`025` FR-CH-049). A null element is allowed only for
    /// `Array(Nullable(T))`; the storage codec enforces it.
    Array(Vec<LiteralValue>),
    /// `026` additive document literal: one canonical BSON value, encoded as
    /// the value's own BSON bytes (type byte + payload) with no element name.
    /// Produced only by the MongoDB filter lowerer. Columnar execution refuses
    /// it (`NotSupported`) rather than trying to coerce it to a column type;
    /// the document executor defined by the same feature is its only consumer.
    Bson(Vec<u8>),
    /// `Tuple(T1, …)` (`025` FR-CH-050): fields in declaration order.
    Tuple(Vec<LiteralValue>),
    /// `Map(K, V)` (`025` FR-CH-051): pairs in insertion order, unique keys.
    Map(Vec<(LiteralValue, LiteralValue)>),
    /// `JSON(...)` (`025` FR-CH-053/172): one document. The JSON value keeps
    /// every native JSON scalar/array/object type; the declared budgets and
    /// typed paths live in [`spacestorage_types::ValueDomain::Json`] and are
    /// enforced when the value is coerced, never by falling back to `String`.
    Json(serde_json::Value),
    /// `Variant(T1, …)` (`025` FR-CH-053): the per-value tag plus the value it
    /// tags. The tag is the exact ClickHouse type spelling of the declared
    /// alternative, so a read preserves which branch was written.
    Variant {
        type_name: String,
        value: Box<LiteralValue>,
    },
    /// `Dynamic([max_types = N])` (`025` FR-CH-053): the same tag/value pair as
    /// `Variant`, with the type chosen per value instead of from a fixed list.
    Dynamic {
        type_name: String,
        value: Box<LiteralValue>,
    },
    /// A serialized aggregate state (`025` FR-CH-054). `values` is the
    /// versioned payload the matching `-Merge`/`finalizeAggregation` decodes;
    /// `function` is the canonical base function so a mismatched reader is
    /// refused by name rather than silently reinterpreting the bytes.
    AggregateState {
        function: String,
        version: u8,
        values: Vec<LiteralValue>,
    },
}

/// Total-order key bytes for one IEEE float, matching `f32::total_cmp`.
pub fn f32_total_key(value: f32) -> [u8; 4] {
    let bits = value.to_bits();
    let key = if bits & 0x8000_0000 != 0 {
        !bits
    } else {
        bits ^ 0x8000_0000
    };
    key.to_be_bytes()
}

/// Total-order key bytes for one IEEE float, matching `f64::total_cmp`.
pub fn f64_total_key(value: f64) -> [u8; 8] {
    let bits = value.to_bits();
    let key = if bits & 0x8000_0000_0000_0000 != 0 {
        !bits
    } else {
        bits ^ 0x8000_0000_0000_0000
    };
    key.to_be_bytes()
}

impl LiteralValue {
    /// Order-preserving canonical bytes derived from the value alone. Unlike
    /// [`crate::columnar_ir::encode_key`] it needs no declared domain, so it is
    /// usable for a hash/dedup key over an already typed literal. It is total
    /// for every W3 scalar; geo arrays are compared element-wise.
    pub fn canonical_key(&self) -> Vec<u8> {
        let mut out = Vec::new();
        match self {
            Self::UInt(v) => {
                out.push(1);
                out.extend_from_slice(&v.to_be_bytes());
            }
            Self::Int(v) => {
                out.push(2);
                out.extend_from_slice(&(*v as u64 ^ 0x8000_0000_0000_0000).to_be_bytes());
            }
            Self::Float(v) => {
                out.push(3);
                out.extend_from_slice(&f64_total_key(*v));
            }
            Self::String(v) => {
                out.push(4);
                out.extend_from_slice(&(v.len() as u64).to_be_bytes());
                out.extend_from_slice(v.as_bytes());
            }
            Self::FixedString(v) => {
                out.push(5);
                out.extend_from_slice(&(v.len() as u64).to_be_bytes());
                out.extend_from_slice(v);
            }
            Self::Date(v) => {
                out.push(6);
                out.extend_from_slice(&(*v as u32 ^ 0x8000_0000).to_be_bytes());
            }
            Self::DateTime(v) => {
                out.push(7);
                out.extend_from_slice(&(*v as u64 ^ 0x8000_0000_0000_0000).to_be_bytes());
            }
            Self::UInt128(v) => {
                out.push(8);
                out.extend_from_slice(&v.to_be_bytes());
            }
            Self::Int128(v) => {
                out.push(9);
                out.extend_from_slice(&(*v as u128 ^ 0x8000_0000_0000_0000_0000_0000_0000_0000).to_be_bytes());
            }
            Self::UInt256(v) => {
                out.push(10);
                let mut bytes = v.to_le_bytes();
                bytes.reverse();
                out.extend_from_slice(&bytes);
            }
            Self::Int256(v) => {
                out.push(11);
                let mut bytes = v.to_le_bytes();
                bytes.reverse();
                bytes[0] ^= 0x80;
                out.extend_from_slice(&bytes);
            }
            Self::Float32(v) => {
                out.push(12);
                out.extend_from_slice(&f32_total_key(*v));
            }
            Self::Bool(v) => {
                out.push(13);
                out.push(u8::from(*v));
            }
            Self::Uuid(v) => {
                out.push(14);
                out.extend_from_slice(v);
            }
            Self::Ipv4(v) => {
                out.push(15);
                out.extend_from_slice(&v.to_be_bytes());
            }
            Self::Ipv6(v) => {
                out.push(16);
                out.extend_from_slice(v);
            }
            Self::Date32(v) => {
                out.push(17);
                out.extend_from_slice(&(*v as u32 ^ 0x8000_0000).to_be_bytes());
            }
            Self::DateTime64 { ticks, precision } => {
                out.push(18);
                out.extend_from_slice(&precision.to_be_bytes());
                out.extend_from_slice(&(*ticks as u64 ^ 0x8000_0000_0000_0000).to_be_bytes());
            }
            Self::Decimal(v) => {
                out.push(19);
                out.extend_from_slice(&v.precision.to_be_bytes());
                out.extend_from_slice(&v.scale.to_be_bytes());
                let mut bytes = v.coefficient.to_le_bytes();
                bytes.reverse();
                bytes[0] ^= 0x80;
                out.extend_from_slice(&bytes);
            }
            Self::Enum { value, .. } => {
                out.push(20);
                out.extend_from_slice(&(*value as u16 ^ 0x8000).to_be_bytes());
            }
            Self::Point(p) => {
                out.push(21);
                push_point(&mut out, *p);
            }
            Self::Ring(points) => {
                out.push(22);
                push_points(&mut out, points);
            }
            Self::Polygon(rings) => {
                out.push(23);
                out.extend_from_slice(&(rings.len() as u64).to_be_bytes());
                for ring in rings {
                    push_points(&mut out, ring);
                }
            }
            Self::MultiPolygon(polygons) => {
                out.push(24);
                out.extend_from_slice(&(polygons.len() as u64).to_be_bytes());
                for polygon in polygons {
                    out.extend_from_slice(&(polygon.len() as u64).to_be_bytes());
                    for ring in polygon {
                        push_points(&mut out, ring);
                    }
                }
            }
            Self::Null => {
                // A distinct, zero-length marker: `NULL` never equals a value
                // and never equals another `NULL` in a join predicate. Grouping
                // and DISTINCT use this key so all nulls share one group.
                out.push(25);
            }
            Self::Array(items) => {
                out.push(26);
                out.extend_from_slice(&(items.len() as u64).to_be_bytes());
                for item in items {
                    let key = item.canonical_key();
                    out.extend_from_slice(&(key.len() as u64).to_be_bytes());
                    out.extend_from_slice(&key);
                }
            }
            Self::Tuple(items) => {
                out.push(27);
                out.extend_from_slice(&(items.len() as u64).to_be_bytes());
                for item in items {
                    let key = item.canonical_key();
                    out.extend_from_slice(&(key.len() as u64).to_be_bytes());
                    out.extend_from_slice(&key);
                }
            }
            Self::Map(pairs) => {
                // Map equality/ordering is defined by the key-sorted pair list,
                // exactly as `Array(Tuple(K, V))` would order.
                out.push(28);
                let mut keys: Vec<(Vec<u8>, Vec<u8>)> = pairs
                    .iter()
                    .map(|(key, value)| (key.canonical_key(), value.canonical_key()))
                    .collect();
                keys.sort();
                out.extend_from_slice(&(keys.len() as u64).to_be_bytes());
                for (key, value) in keys {
                    out.extend_from_slice(&(key.len() as u64).to_be_bytes());
                    out.extend_from_slice(&key);
                    out.extend_from_slice(&(value.len() as u64).to_be_bytes());
                    out.extend_from_slice(&value);
                }
            }
            Self::Json(value) => {
                out.push(29);
                let text = serde_json::to_string(value).unwrap_or_default();
                out.extend_from_slice(&(text.len() as u64).to_be_bytes());
                out.extend_from_slice(text.as_bytes());
            }
            Self::Variant { type_name, value } => {
                out.push(30);
                push_tagged(&mut out, type_name, value);
            }
            Self::Dynamic { type_name, value } => {
                out.push(31);
                push_tagged(&mut out, type_name, value);
            }
            Self::AggregateState {
                function,
                version,
                values,
            } => {
                out.push(32);
                out.extend_from_slice(&(function.len() as u64).to_be_bytes());
                out.extend_from_slice(function.as_bytes());
                out.push(*version);
                out.extend_from_slice(&(values.len() as u64).to_be_bytes());
                for item in values {
                    let key = item.canonical_key();
                    out.extend_from_slice(&(key.len() as u64).to_be_bytes());
                    out.extend_from_slice(&key);
                }
            }
            Self::Bson(bytes) => {
                // Opaque canonical BSON value bytes. Only the document executor
                // interprets them; a columnar consumer refuses the variant.
                out.push(33);
                out.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
                out.extend_from_slice(bytes);
            }
        }
        out
    }
}

fn push_tagged(out: &mut Vec<u8>, type_name: &str, value: &LiteralValue) {
    out.extend_from_slice(&(type_name.len() as u64).to_be_bytes());
    out.extend_from_slice(type_name.as_bytes());
    let key = value.canonical_key();
    out.extend_from_slice(&(key.len() as u64).to_be_bytes());
    out.extend_from_slice(&key);
}

impl LiteralValue {
    /// The smallest domain that types this literal. A bare enum literal carries
    /// only its own mapping; a column context supplies the full declaration.
    pub fn domain(&self) -> spacestorage_types::ValueDomain {
        use spacestorage_types::ValueDomain;
        match self {
            Self::UInt(_) => ValueDomain::Uint64,
            Self::Int(_) => ValueDomain::Int64,
            Self::Float(_) => ValueDomain::Float64,
            Self::String(_) => ValueDomain::Utf8,
            Self::FixedString(bytes) => ValueDomain::FixedString {
                len: bytes.len() as u32,
            },
            Self::Date(_) => ValueDomain::Date,
            Self::DateTime(_) => ValueDomain::DateTime,
            Self::UInt128(_) => ValueDomain::Uint128,
            Self::Int128(_) => ValueDomain::Int128,
            Self::UInt256(_) => ValueDomain::Uint256,
            Self::Int256(_) => ValueDomain::Int256,
            Self::Float32(_) => ValueDomain::Float32,
            Self::Bool(_) => ValueDomain::Bool,
            Self::Uuid(_) => ValueDomain::Uuid,
            Self::Ipv4(_) => ValueDomain::Ipv4,
            Self::Ipv6(_) => ValueDomain::Ipv6,
            Self::Date32(_) => ValueDomain::Date32,
            Self::DateTime64 { precision, .. } => ValueDomain::DateTime64 {
                precision: *precision,
                timezone: None,
            },
            Self::Decimal(value) => ValueDomain::Decimal {
                precision: value.precision,
                scale: value.scale,
            },
            Self::Enum { value, name } => {
                let enum8 = i8::try_from(*value).is_ok();
                let mapping = spacestorage_types::EnumMapping::new(
                    enum8,
                    vec![(name.clone(), *value)],
                )
                .expect("one enum entry is always valid");
                if enum8 {
                    ValueDomain::Enum8 {
                        mapping: std::sync::Arc::new(mapping),
                    }
                } else {
                    ValueDomain::Enum16 {
                        mapping: std::sync::Arc::new(mapping),
                    }
                }
            }
            Self::Point(_) => ValueDomain::Point,
            Self::Ring(_) => ValueDomain::Ring,
            Self::Polygon(_) => ValueDomain::Polygon,
            Self::MultiPolygon(_) => ValueDomain::MultiPolygon,
            Self::Null => ValueDomain::Null,
            Self::Array(items) => ValueDomain::Array {
                inner: Box::new(
                    items
                        .first()
                        .map(LiteralValue::domain)
                        .unwrap_or(ValueDomain::Null),
                ),
                depth: 1,
            },
            Self::Tuple(items) => ValueDomain::Tuple {
                fields: items.iter().map(LiteralValue::domain).collect(),
                names: vec![None; items.len()],
                depth: 1,
                nested: false,
            },
            Self::Map(pairs) => ValueDomain::Map {
                key: Box::new(
                    pairs
                        .first()
                        .map(|(key, _)| key.domain())
                        .unwrap_or(ValueDomain::Null),
                ),
                value: Box::new(
                    pairs
                        .first()
                        .map(|(_, value)| value.domain())
                        .unwrap_or(ValueDomain::Null),
                ),
                depth: 1,
            },
            Self::Json(_) => ValueDomain::Json {
                typed_paths: Vec::new(),
                max_dynamic_paths: spacestorage_types::DEFAULT_JSON_MAX_DYNAMIC_PATHS,
                max_dynamic_types: spacestorage_types::DEFAULT_JSON_MAX_DYNAMIC_TYPES,
                max_dynamic_depth: spacestorage_types::DEFAULT_JSON_MAX_DYNAMIC_DEPTH,
            },
            Self::Variant { value, .. } => ValueDomain::Variant {
                types: vec![value.domain()],
                max_types: spacestorage_types::MAX_VARIANT_TYPES,
            },
            Self::Dynamic { .. } => ValueDomain::Dynamic {
                max_types: spacestorage_types::DEFAULT_DYNAMIC_MAX_TYPES,
            },
            Self::AggregateState { function, .. } => ValueDomain::AggregateFunction {
                function: function.clone(),
                args: Vec::new(),
            },
            // A document literal is opaque bytes to a columnar consumer; it is
            // never a column type. Columnar execution refuses the variant before
            // it ever reaches `domain()`.
            Self::Bson(_) => ValueDomain::Bytes,
        }
    }
}

fn push_point(out: &mut Vec<u8>, point: [f64; 2]) {
    out.extend_from_slice(&f64_total_key(point[0]));
    out.extend_from_slice(&f64_total_key(point[1]));
}

fn push_points(out: &mut Vec<u8>, points: &[[f64; 2]]) {
    out.extend_from_slice(&(points.len() as u64).to_be_bytes());
    for point in points {
        push_point(out, *point);
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Projection {
    pub expr: Expr,
    pub alias: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SortKey {
    pub expr: Expr,
    pub descending: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableTarget {
    pub database: String,
    pub table: String,
}

// `TableSource` and `ReadConsistency` live in `columnar_ir` so the pruning types
// can name them without a second definition; re-export keeps the contract's
// item list in one place.
pub use crate::columnar_ir::{PartitionSpec, SystemTable, TableSource};

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> RelationalPlan {
        RelationalPlan {
            ir_version: IR_VERSION,
            namespace: "default".into(),
            database: Some("default".into()),
            table: "events".into(),
            root: RelationalNode::Project(ProjectNode {
                input: Box::new(RelationalNode::Scan(ScanNode {
                    source: TableSource::User {
                        database: "default".into(),
                        table: "events".into(),
                    },
                    projection: vec![ColumnRef {
                        relation: None,
                        name: "d".into(),
                        ordinal: 0,
                    }],
                    alias: None,
                    final_state: false,
                    predicates: Vec::new(),
                    sample: None,
                })),
                items: vec![Projection {
                    expr: Expr::Column(ColumnRef {
                        relation: None,
                        name: "d".into(),
                        ordinal: 0,
                    }),
                    alias: None,
                }],
            }),
            read_consistency: ReadConsistency::Local,
            settings: BTreeMap::new(),
        }
    }

    /// T018: the plan is pure data — serde round-trips and the type is
    /// `Send + Sync + 'static` with no handle inside.
    #[test]
    fn relational_plan_is_pure_data_and_round_trips() {
        fn assert_send_sync_static<T: Send + Sync + 'static>() {}
        assert_send_sync_static::<RelationalPlan>();
        assert_send_sync_static::<RelationalNode>();

        let plan = plan();
        let json = serde_json::to_string(&plan).unwrap();
        let back: RelationalPlan = serde_json::from_str(&json).unwrap();
        assert_eq!(back, plan);
        assert_eq!(back.ir_version, 1);
        assert!(json.contains("\"ir_version\":1"));
    }
}
