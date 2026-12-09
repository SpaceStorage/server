//! W1 AST (`contracts/chsql-ast.md` §4).
//!
//! Every statement carries its [`Span`]; expressions carry one too, because a
//! refusal must point at the operator that was refused. Names keep their case.

pub use crate::span::Span;

#[derive(Debug, Clone, PartialEq)]
pub struct Statement<T> {
    pub node: T,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum StatementKind {
    CreateTable(CreateTable),
    DropTable(DropTable),
    /// `TRUNCATE TABLE [IF EXISTS] t` (`FR-CH-016`): one durable manifest swap
    /// that leaves the table live and empty.
    TruncateTable(TruncateTable),
    Insert(Insert),
    /// `ALTER TABLE … UPDATE|DELETE|MATERIALIZE TTL` (`FR-CH-080/081/082`).
    AlterTable(AlterTable),
    Select(Select),
    /// `EXPLAIN [AST|SYNTAX|PLAN|PIPELINE|ESTIMATE] <statement>`: lowering
    /// delegates to the inner plan, so `EXPLAIN <refused statement>` reports the
    /// same code and identifier as executing it (`contracts/ir-lowering.md` §2).
    Explain {
        kind: ExplainKind,
        statement: Box<Statement<StatementKind>>,
    },
    /// `DESCRIBE [TABLE] t` / `DESC t` (`FR-CH-017`).
    DescribeTable { name: QualifiedName, span: Span },
    /// `SHOW TABLES [FROM|IN db]` (`FR-CH-017`).
    ShowTables {
        database: Option<Ident>,
        span: Span,
    },
    /// `SHOW CREATE TABLE t` (`FR-CH-017`).
    ShowCreateTable { name: QualifiedName, span: Span },
    /// `SHOW COLUMNS FROM t` (`FR-CH-017`), the same shape as `DESCRIBE`.
    ShowColumns { name: QualifiedName, span: Span },
    /// `SHOW DATABASES` (`FR-CH-017`).
    ShowDatabases { span: Span },
    /// `SHOW SETTINGS`: the `system.settings` rows (`FR-CH-019/256`).
    ShowSettings { span: Span },
    /// `SHOW PROCESSLIST` is refused by name until `system.processes` exists.
    ShowProcesslist { span: Span },
    /// `EXISTS [TABLE] t` (`FR-CH-017`): one `UInt8` row.
    ExistsTable { name: QualifiedName, span: Span },
    /// `EXISTS DATABASE db` (`FR-CH-017`): one `UInt8` row.
    ExistsDatabase { database: Ident, span: Span },
    /// `SET name = value [, …]`: session-scoped settings (`FR-CH-019`).
    Set { settings: Vec<Setting>, span: Span },
    /// `RENAME TABLE a TO b [, c TO d] [ON CLUSTER cluster]` (`FR-CH-016/249`):
    /// one atomic catalog swap, no intermediate name state.
    RenameTable {
        pairs: Vec<RenamePair>,
        /// `TABLE`, `VIEW` or `DICTIONARY`: the object kind the statement names.
        /// The binder validates every source so a wrong-kind `RENAME VIEW` cannot
        /// move a plain table.
        object: RenameObject,
        /// `ON CLUSTER <name>` (`FR-CH-020/135`): the statement is coordinated
        /// through the control plane and executed on every target shard.
        on_cluster: Option<Ident>,
        span: Span,
    },
    /// `EXCHANGE TABLES a AND b [ON CLUSTER cluster]` (`FR-CH-016/249`): both
    /// names exist before and after; the swap is one catalog write.
    ExchangeTables {
        first: QualifiedName,
        second: QualifiedName,
        on_cluster: Option<Ident>,
        span: Span,
    },
    /// `CREATE [OR REPLACE] VIEW [IF NOT EXISTS] name [DEFINER = p]
    /// [SQL SECURITY {DEFINER|INVOKER}] AS SELECT …` (`025` W5 `FR-CH-155`).
    CreateView(CreateView),
    /// `CREATE MATERIALIZED VIEW … TO target AS SELECT …` (`025` W5
    /// `FR-CH-156`). Only the `TO` form is supported; any other form is refused
    /// by name before this AST exists.
    CreateMaterializedView(CreateMaterializedView),
    /// `CREATE DICTIONARY …` (`025` W5 `FR-CH-159`).
    CreateDictionary(CreateDictionary),
    /// `SYSTEM RELOAD DICTIONARY db.name` (`025` W5 `FR-CH-159/163`).
    ReloadDictionary(ReloadDictionary),
    /// `CREATE INDEX [IF NOT EXISTS] name ON [TABLE] t (column) TYPE <type>
    /// GRANULARITY n` (`025` W5 `FR-CH-083`). The type is kept as written; the
    /// executor refuses a type the read path does not consult, by name.
    CreateIndex(CreateIndex),
}

/// `CREATE INDEX … TYPE … GRANULARITY n`.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateIndex {
    pub if_not_exists: bool,
    pub name: Ident,
    pub table: QualifiedName,
    pub column: Ident,
    /// The declared type text, e.g. `bloom_filter(0.01)` or `minmax`.
    pub index_type: String,
    pub granularity: u32,
    pub on_cluster: Option<Ident>,
    pub span: Span,
}

/// `CREATE DICTIONARY [IF NOT EXISTS] name (cols…) PRIMARY KEY key SOURCE(…)
/// LAYOUT(…) LIFETIME(…)`. The layout and source are kept as written so the
/// binder can refuse an unimplemented one by its own name.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateDictionary {
    pub if_not_exists: bool,
    pub name: QualifiedName,
    pub on_cluster: Option<Ident>,
    pub columns: Vec<DictionaryColumn>,
    pub primary_key: Ident,
    pub source: DictionarySourceClause,
    pub layout: DictionaryLayoutClause,
    pub lifetime: DictionaryLifetimeClause,
    pub span: Span,
}

/// One declared dictionary column. The primary key column is the one named by
/// `PRIMARY KEY`; every other column is an attribute.
#[derive(Debug, Clone, PartialEq)]
pub struct DictionaryColumn {
    pub name: Ident,
    pub ty: TypeName,
    pub default: Option<Literal>,
    pub hierarchical: bool,
    pub injective: bool,
    pub span: Span,
}

/// The source clause as written. Only `CLICKHOUSE(TABLE …)` is executable; any
/// other name is refused by name at bind.
#[derive(Debug, Clone, PartialEq)]
pub struct DictionarySourceClause {
    pub source: String,
    /// The `TABLE 'db.name'` value, when the source clause carries one.
    pub table: Option<String>,
    /// The `DB 'name'` value, when present.
    pub database: Option<String>,
    pub span: Span,
}

/// The layout clause as written.
#[derive(Debug, Clone, PartialEq)]
pub struct DictionaryLayoutClause {
    pub layout: String,
    pub span: Span,
}

/// `LIFETIME(MIN n MAX m)` or `LIFETIME(n)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DictionaryLifetimeClause {
    pub min_seconds: u64,
    pub max_seconds: u64,
    pub span: Span,
}

/// `SYSTEM RELOAD DICTIONARY db.name`.
#[derive(Debug, Clone, PartialEq)]
pub struct ReloadDictionary {
    pub name: QualifiedName,
    pub span: Span,
}

/// One `from TO to` arm of `RENAME TABLE`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenamePair {
    pub from: QualifiedName,
    pub to: QualifiedName,
    pub span: Span,
}

/// The declared security model of a normal view (`FR-CH-155`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewSecurity {
    /// Default: the caller's grants authorize the stored query.
    Invoker,
    /// `DEFINER = <principal>` or `SQL SECURITY DEFINER`: the named principal's
    /// grants authorize the stored query, and the principal must still exist at
    /// query time.
    Definer { principal: String },
}

/// `CREATE [OR REPLACE] VIEW …`.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateView {
    pub if_not_exists: bool,
    pub or_replace: bool,
    /// `ALTER TABLE view MODIFY QUERY` (`025` W5 `T201`). The stored security
    /// model is preserved from the live view, and the statement is a durable
    /// replacement, never a new object.
    pub alter: bool,
    pub name: QualifiedName,
    pub on_cluster: Option<Ident>,
    pub security: ViewSecurity,
    pub query: Select,
    pub span: Span,
}

/// `CREATE MATERIALIZED VIEW … TO target AS SELECT …`.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateMaterializedView {
    pub if_not_exists: bool,
    pub or_replace: bool,
    pub name: QualifiedName,
    pub on_cluster: Option<Ident>,
    pub to: QualifiedName,
    pub query: Select,
    /// `REFRESH EVERY n <unit>` (`FR-CH-157`), in seconds. `None` keeps the
    /// T193 insert-trigger form; `Some` is a schedule-driven view with no
    /// trigger.
    pub refresh_every_seconds: Option<u64>,
    pub span: Span,
}

/// The `EXPLAIN` flavour (`FR-CH-018`). A bare `EXPLAIN` means `PLAN`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExplainKind {
    Ast,
    Syntax,
    Plan,
    Pipeline,
    Estimate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QualifiedName {
    /// One part (table) or two (`database.table`). Three-part names are refused
    /// by the parser before this type exists.
    pub parts: Vec<Ident>,
    pub span: Span,
}

impl QualifiedName {
    pub fn database(&self) -> Option<&str> {
        match self.parts.len() {
            2 => Some(self.parts[0].name.as_str()),
            _ => None,
        }
    }

    pub fn table(&self) -> &str {
        &self.parts[self.parts.len() - 1].name
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ident {
    pub name: String,
    pub quoted: bool,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateTable {
    pub if_not_exists: bool,
    pub name: QualifiedName,
    /// `ON CLUSTER <name>` (`FR-CH-020/135`).
    pub on_cluster: Option<Ident>,
    pub columns: Vec<ColumnDef>,
    pub engine: EngineClause,
    pub partition_by: Option<PartitionExpr>,
    pub order_by: Vec<Ident>,
    pub primary_key: Option<Vec<Ident>>,
    /// `SAMPLE BY col`: the column `SELECT … SAMPLE` hashes (`FR-CH-118`).
    pub sample_by: Option<Ident>,
    /// `TTL <column> + INTERVAL n unit <action> [, …]` (`FR-CH-082`).
    pub ttl: Vec<TtlClause>,
    /// Inline `PROJECTION <name> (SELECT …)` clauses (`025` W5 `T200`,
    /// `FR-CH-084`). A projection is declared with the table and materialized
    /// separately; it is never a second copy of the rows.
    pub projections: Vec<ProjectionClause>,
    pub settings: Vec<Setting>,
    pub span: Span,
}

/// One engine argument as written. `ReplacingMergeTree(ver, is_deleted)` names
/// columns, `GraphiteMergeTree('section')` names a string, `Buffer(…)` mixes a
/// target name with numbers; the engine validator is the only place that knows
/// which shape is legal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineArg {
    Ident(String),
    String(String),
    Integer(i64),
}

impl EngineArg {
    pub fn as_ident(&self) -> Option<&str> {
        match self {
            Self::Ident(name) => Some(name),
            _ => None,
        }
    }

    pub fn as_string(&self) -> Option<&str> {
        match self {
            Self::String(value) => Some(value),
            _ => None,
        }
    }

    pub fn as_integer(&self) -> Option<i64> {
        match self {
            Self::Integer(value) => Some(*value),
            _ => None,
        }
    }

    /// The spelling used by `SHOW CREATE TABLE` and the descriptor's persisted
    /// engine-argument list.
    pub fn render(&self) -> String {
        match self {
            Self::Ident(name) => name.clone(),
            Self::String(value) => format!("'{value}'"),
            Self::Integer(value) => value.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineClause {
    /// The engine name as written (`MergeTree` is the plain engine).
    pub name: String,
    pub args: Vec<EngineArg>,
    pub span: Span,
}

/// `INTERVAL n UNIT` in a `TTL` expression.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Interval {
    pub value: i64,
    pub unit: IntervalUnit,
}

impl Interval {
    pub fn seconds(self) -> Option<i64> {
        let unit = match self.unit {
            IntervalUnit::Second => 1,
            IntervalUnit::Minute => 60,
            IntervalUnit::Hour => 3_600,
            IntervalUnit::Day => 86_400,
            IntervalUnit::Week => 604_800,
            // Calendar months/years need a real time-zone calendar; W2 refuses
            // them by name instead of approximating.
            IntervalUnit::Month | IntervalUnit::Year => return None,
        };
        self.value.checked_mul(unit)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntervalUnit {
    Second,
    Minute,
    Hour,
    Day,
    Week,
    Month,
    Year,
}

/// The action a `TTL` clause applies once a row's time has passed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TtlAction {
    Delete,
    Recompress(String),
    MoveToVolume(String),
    MoveToDisk(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TtlClause {
    pub column: Ident,
    pub interval: Interval,
    pub action: TtlAction,
    pub span: Span,
}

/// `PROJECTION <name> (SELECT …)` on a table (`025` W5 `T200`).
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectionClause {
    pub name: Ident,
    pub query: Box<Select>,
    pub span: Span,
}

/// The action an `ALTER TABLE … PROJECTION` command applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectionAction {
    Add,
    Drop,
    Materialize,
    Clear,
}

/// `ALTER TABLE [db.]t <command> [, …]` (`FR-CH-080/081`).
#[derive(Debug, Clone, PartialEq)]
pub struct AlterTable {
    pub if_exists: bool,
    pub name: QualifiedName,
    /// `ON CLUSTER <name>` (`FR-CH-020/135`).
    pub on_cluster: Option<Ident>,
    pub commands: Vec<AlterCommand>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AlterCommand {
    Update {
        assignments: Vec<Assignment>,
        partition: Option<Literal>,
        predicate: Option<Expr>,
        span: Span,
    },
    Delete {
        partition: Option<Literal>,
        predicate: Expr,
        span: Span,
    },
    MaterializeTtl {
        span: Span,
    },
    /// `MOVE PARTITION <sel> TO TABLE <name>` / `TO DISK|VOLUME '<name>'`
    /// (`FR-CH-016/249`). A table destination is one atomic manifest swap across
    /// both tables; a disk/volume destination is refused by name in W2.
    MovePartition {
        partition: PartitionSelector,
        destination: PartitionDestination,
        span: Span,
    },
    /// `DETACH PARTITION <sel>` (`FR-CH-085`): the parts leave the live manifest
    /// and are persisted under the table's `detached/` directory.
    DetachPartition {
        partition: PartitionSelector,
        span: Span,
    },
    /// `DROP PARTITION <sel>` (`FR-CH-085`): the parts leave the live manifest
    /// and their files are deleted; the partition is gone, not detached.
    DropPartition {
        partition: PartitionSelector,
        span: Span,
    },
    /// `ATTACH PARTITION <sel>` (`FR-CH-085`): detached parts return to the live
    /// manifest; a partition with nothing detached is a named error.
    AttachPartition {
        partition: PartitionSelector,
        span: Span,
    },
    /// `REPLACE PARTITION <sel> FROM <table>` (`FR-CH-085`): the destination
    /// partition is replaced by the source table's partition, atomically.
    ReplacePartition {
        partition: PartitionSelector,
        source: QualifiedName,
        span: Span,
    },
    /// `FETCH PARTITION <sel> FROM <table>` (`FR-CH-085`): copy the source
    /// table's partition into an empty destination partition.
    FetchPartition {
        partition: PartitionSelector,
        source: QualifiedName,
        span: Span,
    },
    /// `MODIFY COLUMN <name> <type>` (`FR-CH-062`): the declared type of one
    /// column changes. The binder checks compatibility; the executor rewrites
    /// every live part (or refuses by name when the conversion is not defined).
    ModifyColumn {
        column: Ident,
        ty: TypeName,
        /// `CODEC(...)`; `None` keeps the existing codec (`T174`).
        codec: Option<CodecSpec>,
        span: Span,
    },
    /// `ADD|DROP|MATERIALIZE|CLEAR PROJECTION <name>` (`025` W5 `T200`,
    /// `FR-CH-084`). Only `ADD` carries a query body.
    Projection {
        action: ProjectionAction,
        name: Ident,
        query: Option<Box<Select>>,
        span: Span,
    },
}

/// Which partition an `ALTER TABLE … PARTITION` command addresses.
#[derive(Debug, Clone, PartialEq)]
pub enum PartitionSelector {
    /// `PARTITION <literal>`: the partition-key value as written.
    Key(Literal),
    /// `PARTITION ID '<id>'`: the stored partition id, never re-derived.
    Id(String),
}

/// Best-effort text for a literal used by partition-key spelling.
fn literal_text(literal: &Literal) -> String {
    match literal {
        Literal::Integer(value) => value.to_string(),
        Literal::Float(value) => value.to_string(),
        Literal::String(value) => value.clone(),
        Literal::Date(value) => value.to_string(),
        Literal::DateTime(value) => value.to_string(),
        Literal::Null => "NULL".into(),
        Literal::Array(items) => format!(
            "[{}]",
            items.iter().map(literal_text).collect::<Vec<_>>().join(",")
        ),
        Literal::Tuple(items) => format!(
            "({})",
            items.iter().map(literal_text).collect::<Vec<_>>().join(",")
        ),
        Literal::Map(pairs) => format!(
            "{{{}}}",
            pairs
                .iter()
                .map(|(key, value)| format!("{}:{}", literal_text(key), literal_text(value)))
                .collect::<Vec<_>>()
                .join(",")
        ),
    }
}

impl PartitionSelector {
    /// The text the descriptor resolves against the live manifest.
    pub fn text(&self) -> String {
        match self {
            Self::Key(literal) => match literal {
                Literal::Integer(value) => value.to_string(),
                Literal::Float(value) => value.to_string(),
                Literal::String(value) => value.clone(),
                Literal::Date(value) => value.to_string(),
                Literal::DateTime(value) => value.to_string(),
                Literal::Null => "NULL".into(),
                Literal::Array(items) => format!(
                    "[{}]",
                    items.iter().map(literal_text).collect::<Vec<_>>().join(",")
                ),
                Literal::Tuple(items) => format!(
                    "({})",
                    items.iter().map(literal_text).collect::<Vec<_>>().join(",")
                ),
                Literal::Map(pairs) => format!(
                    "{{{}}}",
                    pairs
                        .iter()
                        .map(|(key, value)| format!("{}:{}", literal_text(key), literal_text(value)))
                        .collect::<Vec<_>>()
                        .join(",")
                ),
            },
            Self::Id(value) => value.clone(),
        }
    }

    /// `PARTITION ID` bypasses key derivation.
    pub fn by_id(&self) -> bool {
        matches!(self, Self::Id(_))
    }
}

/// Where `MOVE PARTITION` sends the parts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PartitionDestination {
    Table(QualifiedName),
    Disk(String),
    Volume(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Assignment {
    pub column: Ident,
    pub expr: Expr,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDef {
    pub name: Ident,
    pub ty: TypeName,
    pub default: Option<Literal>,
    pub comment: Option<String>,
    /// `CODEC(...)`: the declared per-column compression chain (`T174`).
    pub codec: Option<CodecSpec>,
    pub span: Span,
}

/// One parsed `CODEC(...)` chain. Validation (unknown name, bad level, an
/// unsupported domain) happens in `sema` so the front end owns the wire code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodecSpec {
    pub elements: Vec<CodecElement>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodecElement {
    pub name: String,
    pub params: Vec<i32>,
    pub span: Span,
}

/// The 13 W1 type productions (`contracts/chsql-ast.md` §3.2). A refused type
/// never reaches this enum: `parser::types` returns `48` naming it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeName {
    UInt8,
    UInt16,
    UInt32,
    UInt64,
    UInt128,
    UInt256,
    Int8,
    Int16,
    Int32,
    Int64,
    Int128,
    Int256,
    Float32,
    Float64,
    Bool,
    String,
    Uuid,
    Date,
    Date32,
    DateTime,
    DateTime64 {
        precision: u8,
        timezone: Option<spacestorage_types::FixedTimeZone>,
    },
    Decimal {
        precision: u8,
        scale: u8,
    },
    FixedString(u64),
    Enum8(std::sync::Arc<spacestorage_types::EnumMapping>),
    Enum16(std::sync::Arc<spacestorage_types::EnumMapping>),
    Ipv4,
    Ipv6,
    Point,
    Ring,
    Polygon,
    MultiPolygon,
    /// `Nullable(T)` (`025` FR-CH-047): a null-bitmap wrapper over `T`.
    Nullable(Box<TypeName>),
    /// `LowCardinality(T)` (`025` FR-CH-048): dictionary metadata over `T`.
    LowCardinality(Box<TypeName>),
    /// `Array(T)` (`025` FR-CH-049).
    Array(Box<TypeName>),
    /// `Tuple(T1, …)` with optional declared field names (`025` FR-CH-050).
    Tuple(Vec<TypeName>, Vec<Option<String>>),
    /// `Map(K, V)` (`025` FR-CH-051).
    Map(Box<TypeName>, Box<TypeName>),
    /// `Nested(a T1, …)` (`025` FR-CH-052): stored as `Array(Tuple(…))` with
    /// named fields; the spelling stays `Nested(...)`.
    Nested(Vec<(String, TypeName)>),
    /// `JSON(...)` (`025` FR-CH-053/172): declared budgets plus optional typed
    /// paths (`JSON(a UInt32, …)`). The defaults are applied by the parser.
    Json {
        typed_paths: Vec<(String, TypeName)>,
        max_dynamic_paths: u32,
        max_dynamic_types: u32,
        max_dynamic_depth: u16,
    },
    /// `Variant(T1, …)` (`025` FR-CH-053).
    Variant(Vec<TypeName>),
    /// `Dynamic([max_types = N])` (`025` FR-CH-053).
    Dynamic { max_types: u32 },
    /// `AggregateFunction(func, [arg …])` (`025` FR-CH-054).
    AggregateFunction {
        function: String,
        args: Vec<TypeName>,
    },
    /// `SimpleAggregateFunction(func, T)` (`025` FR-CH-054).
    SimpleAggregateFunction {
        function: String,
        arg: Box<TypeName>,
    },
}

impl TypeName {
    /// Exact ClickHouse spelling. Parameterised types carry their arguments.
    pub fn as_str(&self) -> String {
        match self {
            Self::UInt8 => "UInt8".into(),
            Self::UInt16 => "UInt16".into(),
            Self::UInt32 => "UInt32".into(),
            Self::UInt64 => "UInt64".into(),
            Self::UInt128 => "UInt128".into(),
            Self::UInt256 => "UInt256".into(),
            Self::Int8 => "Int8".into(),
            Self::Int16 => "Int16".into(),
            Self::Int32 => "Int32".into(),
            Self::Int64 => "Int64".into(),
            Self::Int128 => "Int128".into(),
            Self::Int256 => "Int256".into(),
            Self::Float32 => "Float32".into(),
            Self::Float64 => "Float64".into(),
            Self::Bool => "Bool".into(),
            Self::String => "String".into(),
            Self::Uuid => "UUID".into(),
            Self::Date => "Date".into(),
            Self::Date32 => "Date32".into(),
            Self::DateTime => "DateTime".into(),
            Self::DateTime64 { precision, timezone } => match timezone {
                Some(zone) => format!("DateTime64({precision}, '{}')", zone.name()),
                None => format!("DateTime64({precision})"),
            },
            Self::Decimal { precision, scale } => format!("Decimal({precision}, {scale})"),
            Self::FixedString(len) => format!("FixedString({len})"),
            Self::Enum8(mapping) => format!("Enum8({})", mapping.body()),
            Self::Enum16(mapping) => format!("Enum16({})", mapping.body()),
            Self::Ipv4 => "IPv4".into(),
            Self::Ipv6 => "IPv6".into(),
            Self::Point => "Point".into(),
            Self::Ring => "Ring".into(),
            Self::Polygon => "Polygon".into(),
            Self::MultiPolygon => "MultiPolygon".into(),
            Self::Nullable(inner) => format!("Nullable({})", inner.as_str()),
            Self::LowCardinality(inner) => format!("LowCardinality({})", inner.as_str()),
            Self::Array(inner) => match &**inner {
                Self::Tuple(fields, names) => format!(
                    "Array(Tuple({}))",
                    fields
                        .iter()
                        .zip(names)
                        .map(|(field, name)| match name {
                            Some(name) => format!("{name} {}", field.as_str()),
                            None => field.as_str(),
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                other => format!("Array({})", other.as_str()),
            },
            Self::Tuple(fields, names) => format!(
                "Tuple({})",
                fields
                    .iter()
                    .zip(names)
                    .map(|(field, name)| match name {
                        Some(name) => format!("{name} {}", field.as_str()),
                        None => field.as_str(),
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::Map(key, value) => format!("Map({}, {})", key.as_str(), value.as_str()),
            Self::Nested(fields) => format!(
                "Nested({})",
                fields
                    .iter()
                    .map(|(name, ty)| format!("{name} {}", ty.as_str()))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::Json {
                typed_paths,
                max_dynamic_paths,
                max_dynamic_types,
                max_dynamic_depth,
            } => {
                let mut parts = vec![
                    format!("max_dynamic_paths={max_dynamic_paths}"),
                    format!("max_dynamic_types={max_dynamic_types}"),
                    format!("max_dynamic_depth={max_dynamic_depth}"),
                ];
                parts.extend(
                    typed_paths
                        .iter()
                        .map(|(path, ty)| format!("{path} {}", ty.as_str())),
                );
                format!("JSON({})", parts.join(", "))
            }
            Self::Variant(types) => format!(
                "Variant({})",
                types
                    .iter()
                    .map(TypeName::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::Dynamic { max_types } => {
                if *max_types == spacestorage_types::DEFAULT_DYNAMIC_MAX_TYPES {
                    "Dynamic".into()
                } else {
                    format!("Dynamic(max_types={max_types})")
                }
            }
            Self::AggregateFunction { function, args } => format!(
                "AggregateFunction({function}{})",
                if args.is_empty() {
                    String::new()
                } else {
                    format!(
                        ", {}",
                        args.iter()
                            .map(TypeName::as_str)
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                }
            ),
            Self::SimpleAggregateFunction { function, arg } => {
                format!("SimpleAggregateFunction({function}, {})", arg.as_str())
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PartitionExpr {
    ToYYYYMM(Ident),
    ToYYYYMMDD(Ident),
    /// `PARTITION BY col`; accepted only when the column is `Date`/`DateTime`
    /// (`contracts/chsql-ast.md` §3.1), refused `53` by `sema` otherwise.
    Column(Ident),
}

impl PartitionExpr {
    pub fn column(&self) -> &Ident {
        match self {
            Self::ToYYYYMM(column) | Self::ToYYYYMMDD(column) | Self::Column(column) => column,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Setting {
    pub name: Ident,
    pub value: Literal,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DropTable {
    pub if_exists: bool,
    pub name: QualifiedName,
    /// `TABLE`, `VIEW` or `DICTIONARY`: `DROP TABLE` stays unrestricted (a view
    /// and a dictionary are catalog entries too); the other two validate the
    /// live engine at bind.
    pub object: DropObject,
    /// `ON CLUSTER <name>` (`FR-CH-020/135`).
    pub on_cluster: Option<Ident>,
    /// `SYNC` is accepted as a no-op: a W1 drop is synchronous.
    pub sync: bool,
    pub span: Span,
}

/// The object kind a `DROP` statement names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropObject {
    Table,
    View,
    Dictionary,
}

/// The object kind a `RENAME` statement names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenameObject {
    Table,
    View,
    Dictionary,
}

/// `TRUNCATE TABLE [IF EXISTS] t` (`FR-CH-016/SC-CH-002`).
#[derive(Debug, Clone, PartialEq)]
pub struct TruncateTable {
    pub if_exists: bool,
    pub name: QualifiedName,
    /// `ON CLUSTER <name>` (`FR-CH-020/135`).
    pub on_cluster: Option<Ident>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Insert {
    pub table: QualifiedName,
    pub columns: Option<Vec<Ident>>,
    pub source: InsertSource,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum InsertSource {
    Values(Vec<Vec<Expr>>),
    /// `INSERT INTO t SELECT …` — W1 accepts it and lowers to
    /// `Insert { input: Project { Scan } }`.
    Select(Box<Select>),
    /// `INSERT INTO t FORMAT <name>` (`T173`): the payload arrives out of band
    /// from the transport (the HTTP body) and is decoded before execution. A
    /// recognized but unimplemented format is refused by name at execution,
    /// before the payload is read.
    Format { format: Format },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Select {
    pub projection: Vec<SelectItem>,
    pub distinct: bool,
    pub ctes: Vec<Cte>,
    pub from: FromSource,
    pub joins: Vec<JoinClause>,
    /// `[LEFT] ARRAY JOIN expr [AS alias], …` (`T151`).
    pub array_join: Option<ArrayJoin>,
    pub set_ops: Vec<SetOpArm>,
    pub prewhere: Option<Expr>,
    pub filter: Option<Expr>,
    pub group_by: Vec<Expr>,
    pub group_all: bool,
    pub group_sets: GroupSet,
    pub with_totals: bool,
    pub having: Option<Expr>,
    pub order_by: Vec<OrderItem>,
    pub limit: Option<u64>,
    pub offset: Option<u64>,
    pub with_ties: bool,
    pub settings: Vec<Setting>,
    pub format: Option<Format>,
    pub span: Span,
}

/// `WITH name AS (SELECT …)`: a non-recursive common table expression. A
/// recursive CTE is refused by name in the parser (`T150`).
#[derive(Debug, Clone, PartialEq)]
pub struct Cte {
    pub name: Ident,
    pub query: Box<Select>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FromSource {
    Table {
        name: QualifiedName,
        alias: Option<Ident>,
        /// `FROM t FINAL`: read the engine's final state (`FR-CH-119`).
        final_state: bool,
        /// `FROM t SAMPLE fraction`: a deterministic hash sample over the
        /// declared `SAMPLE BY` column (`FR-CH-118`).
        sample: Option<SampleClause>,
    },
    Subquery {
        query: Box<Select>,
        alias: Option<Ident>,
    },
    /// A safe table function in `FROM` (`T172`, `FR-CH-180`): `numbers(…)`,
    /// `numbers_mt(…)`, `values(…)`, `generateRandom(…)`. External names are
    /// refused by sema, never opened.
    TableFunction {
        name: QualifiedName,
        args: Vec<Expr>,
        alias: Option<Ident>,
    },
    None,
}

impl FromSource {
    pub fn span(&self) -> Span {
        match self {
            Self::Table { name, .. } => name.span,
            Self::Subquery { query, .. } => query.span,
            Self::TableFunction { name, .. } => name.span,
            Self::None => Span::new(0, 0),
        }
    }
}

/// `SELECT … FROM t SAMPLE <fraction>`: a fraction in `(0, 1]`. ClickHouse also
/// accepts an absolute row count (`SAMPLE 1000`); that form is refused by the
/// parser because only the engine knows a table's row count (`FR-CH-118`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SampleClause {
    pub fraction: f64,
    pub span: Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinType {
    Inner,
    Left,
    Right,
    Full,
    Cross,
    LeftSemi,
    LeftAnti,
    Asof,
}

#[derive(Debug, Clone, PartialEq)]
pub struct JoinClause {
    pub kind: JoinType,
    pub global: bool,
    pub source: FromSource,
    pub on: Option<Expr>,
    pub span: Span,
}

/// `[LEFT] ARRAY JOIN arr [AS alias], …` (`T151`). One row per element of the
/// joined arrays; `LEFT` keeps a default row when an array is empty.
#[derive(Debug, Clone, PartialEq)]
pub struct ArrayJoin {
    pub left: bool,
    pub items: Vec<ArrayJoinItem>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ArrayJoinItem {
    pub expr: Expr,
    pub alias: Option<Ident>,
    pub span: Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetOpKind {
    Union,
    UnionAll,
    Intersect,
    Except,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SetOpArm {
    pub kind: SetOpKind,
    pub select: Box<Select>,
    pub span: Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GroupSet {
    #[default]
    None,
    Rollup,
    Cube,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SelectItem {
    Wildcard,
    /// `* EXCEPT (a, b)`: all columns except the named ones (FR-CH-007).
    WildcardExcept(Vec<Ident>),
    /// `* REPLACE (expr AS column)`: all columns, with the named ones replaced.
    WildcardReplace(Vec<(Expr, Ident)>),
    /// `COLUMNS('regex')` / `COLUMNS(a, b)`: the matching columns in table order.
    Columns(Vec<ColumnMatcher>),
    Column { name: Ident, alias: Option<Ident> },
    /// A full projection expression (`sum(x) AS total`, `a + 1`, …).
    Expression { expr: Expr, alias: Option<Ident> },
}

/// One selector inside `COLUMNS(...)`: a regular expression or an explicit
/// column name.
#[derive(Debug, Clone, PartialEq)]
pub enum ColumnMatcher {
    Regex(String),
    Name(Ident),
}

#[derive(Debug, Clone, PartialEq)]
pub struct OrderItem {
    pub expr: Expr,
    pub direction: Direction,
    pub nulls: NullsOrder,
    pub span: Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Asc,
    Desc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NullsOrder {
    Default,
    First,
    Last,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Native,
    RowBinary,
    Csv,
    Tsv,
    JsonEachRow,
    Xml,
    MsgPack,
    Parquet,
    Orc,
    Arrow,
    Avro,
    Protobuf,
}

impl Format {
    /// The one format table shared with the output encoder. A recognized but
    /// unimplemented format parses to its variant and is refused by name at
    /// execution, before any row is produced (`FR-CH-194`).
    pub fn parse(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "native" => Some(Self::Native),
            "rowbinary" => Some(Self::RowBinary),
            "csv" => Some(Self::Csv),
            "tsv" | "tabseparated" => Some(Self::Tsv),
            "jsoneachrow" => Some(Self::JsonEachRow),
            "xml" => Some(Self::Xml),
            "msgpack" | "messagepack" => Some(Self::MsgPack),
            "parquet" => Some(Self::Parquet),
            "orc" => Some(Self::Orc),
            "arrow" => Some(Self::Arrow),
            "avro" => Some(Self::Avro),
            "protobuf" => Some(Self::Protobuf),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Native => "Native",
            Self::RowBinary => "RowBinary",
            Self::Csv => "CSV",
            Self::Tsv => "TSV",
            Self::JsonEachRow => "JSONEachRow",
            Self::Xml => "XML",
            Self::MsgPack => "MsgPack",
            Self::Parquet => "Parquet",
            Self::Orc => "ORC",
            Self::Arrow => "Arrow",
            Self::Avro => "Avro",
            Self::Protobuf => "Protobuf",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Literal(Literal, Span),
    /// One or two parts; a three-part name is refused by the parser.
    Column(QualifiedName),
    /// A scalar subquery `(SELECT …)`; correlated forms are refused by `sema`.
    Subquery(Box<Select>, Span),
    /// `EXISTS (SELECT …)`.
    Exists {
        subquery: Box<Select>,
        negated: bool,
        span: Span,
    },
    /// `expr IN (SELECT …)`; `sema` decorrelates the uncorrelated form into a
    /// semi/anti join and refuses a correlated one by name.
    InSubquery {
        expr: Box<Expr>,
        subquery: Box<Select>,
        negated: bool,
        span: Span,
    },
    /// A function call. Aggregate calls are recognised by `sema`; any other
    /// name is refused there by name (`46`), never silently treated as data.
    /// `over` turns the call into a window function (`FR-CH-011/179`).
    Function {
        name: Ident,
        /// Aggregate parameters written before the argument list, e.g. the
        /// `N` in `groupArray(N)(x)` (`T143`). Empty for every ordinary call.
        params: Vec<Expr>,
        args: Vec<Expr>,
        /// `count(DISTINCT x)`.
        distinct: bool,
        over: Option<WindowSpec>,
        span: Span,
    },
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
        span: Span,
    },
    /// `CAST(x AS T)`, `x::T`, `accurateCast(x, 'T')` (`025` FR-CH-057).
    Cast {
        expr: Box<Expr>,
        ty: TypeName,
        mode: spacestorage_query::relational::CastMode,
        span: Span,
    },
    Binary {
        op: BinaryOp,
        left: Box<Expr>,
        right: Box<Expr>,
        span: Span,
    },
    Between {
        expr: Box<Expr>,
        low: Box<Expr>,
        high: Box<Expr>,
        negated: bool,
        span: Span,
    },
    InList {
        expr: Box<Expr>,
        list: Vec<Expr>,
        negated: bool,
        span: Span,
    },
    /// `{name:Type}`: a query parameter (`FR-CH-021`). `params::resolve`
    /// replaces it with a typed literal before name resolution; `sema` never
    /// sees an unresolved parameter.
    Parameter {
        name: Ident,
        ty: TypeName,
        span: Span,
    },
}

impl Expr {
    pub fn span(&self) -> Span {
        match self {
            Self::Literal(_, span)
            | Self::Function { span, .. }
            | Self::Unary { span, .. }
            | Self::Cast { span, .. }
            | Self::Binary { span, .. }
            | Self::Between { span, .. }
            | Self::InList { span, .. }
            | Self::Subquery(_, span)
            | Self::Exists { span, .. }
            | Self::InSubquery { span, .. }
            | Self::Parameter { span, .. } => *span,
            Self::Column(name) => name.span,
        }
    }
}

/// The `OVER (...)` clause of a window call (`FR-CH-011`).
#[derive(Debug, Clone, PartialEq)]
pub struct WindowSpec {
    pub partition_by: Vec<Expr>,
    pub order_by: Vec<OrderItem>,
    /// `None` means the SQL default: `RANGE UNBOUNDED PRECEDING … CURRENT ROW`
    /// when there is an `ORDER BY`, otherwise the whole partition.
    pub frame: Option<WindowFrame>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowFrameKind {
    Rows,
    /// Only peer boundaries are executed; a numeric `RANGE` offset is refused
    /// `48` by the parser.
    Range,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowFrameBound {
    UnboundedPreceding,
    Preceding(u64),
    CurrentRow,
    Following(u64),
    UnboundedFollowing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowFrame {
    pub kind: WindowFrameKind,
    pub start: WindowFrameBound,
    pub end: WindowFrameBound,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Neg,
    Not,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

impl BinaryOp {
    pub fn is_comparison(self) -> bool {
        matches!(
            self,
            Self::Eq | Self::NotEq | Self::Lt | Self::LtEq | Self::Gt | Self::GtEq
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Literal {
    /// `i128` so both `UInt64::MAX` and `Int64::MIN` round-trip before `sema`
    /// narrows to the target domain.
    Integer(i128),
    Float(f64),
    String(String),
    /// Days since 1970-01-01.
    Date(i32),
    /// Seconds since epoch, UTC.
    DateTime(i64),
    /// Only valid inside an `IN` list under W1 rules; a value position refuses it.
    Null,
    /// `[a, b, …]` (`T166`). Elements are literals so the value is constant.
    Array(Vec<Literal>),
    /// `(a, b, …)` with at least two elements; a one-element parenthesised
    /// expression is not a tuple.
    Tuple(Vec<Literal>),
    /// `map(k, v, …)` over literal arguments, stored as key/value pairs.
    Map(Vec<(Literal, Literal)>),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ident(name: &str, start: u32) -> Ident {
        Ident {
            name: name.into(),
            quoted: false,
            span: Span::new(start as usize, start as usize + name.len()),
        }
    }

    fn qualified(name: &str, start: u32) -> QualifiedName {
        let part = ident(name, start);
        QualifiedName {
            span: part.span,
            parts: vec![part],
        }
    }

    fn expr() -> Expr {
        Expr::Literal(Literal::Integer(1), Span::new(0, 1))
    }

    /// T009: construct one of each statement and assert every node carries a
    /// non-empty span.
    #[test]
    fn every_ast_node_carries_its_span() {
        let span = Span::new(0, 10);
        let select = Select {
            projection: vec![SelectItem::Column {
                name: ident("a", 0),
                alias: None,
            }],
            from: FromSource::Table {
                name: qualified("t", 3),
                alias: None,
                final_state: false,
                sample: None,
            },
            ctes: vec![],
            joins: vec![],
            set_ops: vec![],
            filter: Some(expr()),
            prewhere: None,
            array_join: None,
            group_by: vec![],
            group_all: false,
            group_sets: GroupSet::None,
            with_totals: false,
            having: None,
            distinct: false,
            order_by: vec![OrderItem {
                expr: Expr::Column(qualified("a", 0)),
                direction: Direction::Asc,
                nulls: NullsOrder::Default,
                span: Span::new(0, 1),
            }],
            limit: Some(1),
            offset: Some(0),
            with_ties: false,
            settings: vec![],
            format: Some(Format::Tsv),
            span,
        };
        let statements = vec![
            Statement {
                node: StatementKind::CreateTable(CreateTable {
                    if_not_exists: false,
                    name: qualified("t", 0),
                    on_cluster: None,
                    columns: vec![ColumnDef {
                        name: ident("a", 0),
                        ty: TypeName::Int32,
                        default: None,
                        comment: None,
                        codec: None,
                        span: Span::new(0, 2),
                    }],
                    engine: EngineClause {
                        name: "MergeTree".into(),
                        args: vec![],
                        span: Span::new(0, 9),
                    },
                    partition_by: None,
                    order_by: vec![ident("a", 0)],
                    primary_key: None,
                    sample_by: None,
                    ttl: vec![],
                    projections: vec![],
                    settings: vec![],
                    span,
                }),
                span,
            },
            Statement {
                node: StatementKind::DropTable(DropTable {
                    if_exists: true,
                    object: DropObject::Table,
                    name: qualified("t", 0),
                    on_cluster: None,
                    sync: true,
                    span,
                }),
                span,
            },
            Statement {
                node: StatementKind::Insert(Insert {
                    table: qualified("t", 0),
                    columns: Some(vec![ident("a", 0)]),
                    source: InsertSource::Values(vec![vec![expr()]]),
                    span,
                }),
                span,
            },
            Statement {
                node: StatementKind::Select(select.clone()),
                span,
            },
            Statement {
                node: StatementKind::Explain {
                    kind: ExplainKind::Plan,
                    statement: Box::new(Statement {
                        node: StatementKind::Select(select.clone()),
                        span,
                    }),
                },
                span,
            },
        ];
        for statement in statements {
            assert!(statement.span.start < statement.span.end, "{statement:?}");
        }
        assert!(expr().span().start < expr().span().end);
        assert!(select.span.start < select.span.end);
    }
}
