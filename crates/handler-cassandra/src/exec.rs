//! CQL execution: schema changes, mutations and reads.
//!
//! The executor is deliberately synchronous and free of I/O orchestration: it
//! reads through [`TableAccess`], and returns mutations for the engine to
//! append to the commit log and apply. That keeps durability, replication and
//! scheduling out of the statement semantics.
//!
//! Storage layout used here:
//!
//! * partition-key columns live in [`Partition::static_cells`] because they are
//!   constant for the whole partition,
//! * clustering columns live as row cells under their clustering prefix, so a
//!   read reconstructs the full primary key without a reversible key codec,
//! * `set`/`map` members are per-element cells (`CellKey::path`), everything
//!   else is a whole-value cell.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use spacestorage_types::{CqlType, CqlValue};

use crate::ast::{
    Assignment, Batch, BatchKind, BatchStatement, ColumnKindAst, CompareOp, CreateIndex,
    CreateKeyspace,
    CreateTable, CreateType, CreateView, DeleteStatement, Expr, IndexTarget, InsertStatement,
    Relation, SelectItem, SelectStatement, Statement, TableRef, UpdateStatement,
};
use crate::error::{CassandraError, Result};
use crate::engine::Consistency;
use crate::keys;
use crate::schema::{
    ClusteringOrder, Column, ColumnKind, Index, Keyspace, MaterializedView, Schema, Table,
    TableDefinition, TableOptions, Udt,
};
use crate::store::{now_ms, Cell, CellKey, Mutation, Partition, TableStore};

mod ddl;
pub(crate) mod write;

pub use ddl::{
    apply_ddl, expr_to_cql, parse_inline_options, parse_inline_options_public, relations_to_cql,
};
pub use write::{LwtCompare, WriteOutcome};

// ---------------------------------------------------------------------------
// Results
// ---------------------------------------------------------------------------

/// One result column, fully qualified the way drivers expect.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnSpec {
    pub keyspace: String,
    pub table: String,
    pub name: String,
    pub ty: CqlType,
}

impl ColumnSpec {
    pub fn new(keyspace: &str, table: &str, name: &str, ty: CqlType) -> Self {
        Self {
            keyspace: keyspace.to_string(),
            table: table.to_string(),
            name: name.to_string(),
            ty,
        }
    }
}

/// A materialised result set. Cell bytes are already the protocol serialization
/// for the column type, so the wire layer only frames them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RowSet {
    pub columns: Vec<ColumnSpec>,
    pub rows: Vec<Vec<Option<Vec<u8>>>>,
    /// Opaque continuation token when the page was truncated.
    pub paging_state: Option<Vec<u8>>,
}

impl RowSet {
    pub fn empty(columns: Vec<ColumnSpec>) -> Self {
        Self {
            columns,
            rows: Vec::new(),
            paging_state: None,
        }
    }

    fn push_row(&mut self, values: Vec<Option<Vec<u8>>>) {
        self.rows.push(values);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeType {
    Created,
    Updated,
    Dropped,
}

impl ChangeType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Created => "CREATED",
            Self::Updated => "UPDATED",
            Self::Dropped => "DROPPED",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaTarget {
    Keyspace,
    Table,
    Type,
    Function,
    Aggregate,
}

impl SchemaTarget {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Keyspace => "KEYSPACE",
            Self::Table => "TABLE",
            Self::Type => "TYPE",
            Self::Function => "FUNCTION",
            Self::Aggregate => "AGGREGATE",
        }
    }
}

/// One `SCHEMA_CHANGE` notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaChange {
    pub change: ChangeType,
    pub target: SchemaTarget,
    pub keyspace: String,
    pub object: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ExecResult {
    Void,
    Rows(RowSet),
    SetKeyspace(String),
    SchemaChange(Vec<SchemaChange>),
}

impl ExecResult {
    pub fn rows(self) -> Option<RowSet> {
        match self {
            Self::Rows(rows) => Some(rows),
            _ => None,
        }
    }
}

/// DDL side effects the engine must act on (open/drop table stores).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DdlOutcome {
    pub result: Option<ExecResult>,
    pub created_tables: Vec<(String, String)>,
    pub dropped_tables: Vec<(String, String)>,
    pub truncated: Vec<(String, String)>,
    /// `true` when the schema registry changed and must be persisted.
    pub schema_changed: bool,
}

// ---------------------------------------------------------------------------
// Bind parameters
// ---------------------------------------------------------------------------

/// Options that come from the protocol frame rather than the CQL text.
#[derive(Debug, Clone, Default)]
pub struct SelectOptions {
    pub page_size: Option<usize>,
    /// Protocol v5 `Page_size_in_bytes`: a byte budget for the page instead of
    /// a row count. At least one row is always returned.
    pub page_size_bytes: Option<usize>,
    pub paging_state: Option<Vec<u8>>,
    pub limit: Option<usize>,
}

/// Values supplied by the client for `?` markers, in marker order.
#[derive(Debug, Clone, Copy, Default)]
pub struct Params<'a> {
    pub values: &'a [Option<Vec<u8>>],
}

impl<'a> Params<'a> {
    pub fn new(values: &'a [Option<Vec<u8>>]) -> Self {
        Self { values }
    }

    fn get(&self, position: usize, ty: &CqlType) -> Result<Option<CqlValue>> {
        let raw = self.values.get(position).ok_or_else(|| {
            CassandraError::Invalid(format!(
                "Not enough bind variables: expected at least {} but got {}",
                position + 1,
                self.values.len()
            ))
        })?;
        CqlValue::decode(ty, raw.as_deref())
            .map_err(|e| CassandraError::Invalid(format!("Invalid value for bind marker: {e}")))
    }
}

// ---------------------------------------------------------------------------
// JSON rendering
// ---------------------------------------------------------------------------

/// JSON rendering used by the administration API and the workbench.
///
/// Scalars map to JSON scalars; values JSON cannot represent exactly
/// (`decimal`, `varint`, `blob`, `uuid`, dates and durations) keep their
/// canonical CQL text form, so nothing is silently lossy.
pub fn value_to_serde_json(value: &CqlValue) -> serde_json::Value {
    use serde_json::Value;
    match value {
        CqlValue::Ascii(v) | CqlValue::Text(v) => Value::String(v.clone()),
        CqlValue::Boolean(v) => Value::Bool(*v),
        CqlValue::Bigint(v) | CqlValue::Counter(v) => Value::from(*v),
        CqlValue::Int(v) => Value::from(*v),
        CqlValue::Smallint(v) => Value::from(*v),
        CqlValue::Tinyint(v) => Value::from(*v),
        CqlValue::Double(v) => serde_json::Number::from_f64(*v)
            .map(Value::Number)
            .unwrap_or_else(|| Value::String(v.to_string())),
        CqlValue::Float(v) => serde_json::Number::from_f64(f64::from(*v))
            .map(Value::Number)
            .unwrap_or_else(|| Value::String(v.to_string())),
        CqlValue::Blob(bytes) => {
            let mut out = String::with_capacity(2 + bytes.len() * 2);
            out.push_str("0x");
            for byte in bytes {
                use std::fmt::Write as _;
                let _ = write!(out, "{byte:02x}");
            }
            Value::String(out)
        }
        CqlValue::Decimal(_)
        | CqlValue::Varint(_)
        | CqlValue::Duration(_)
        | CqlValue::Inet(_)
        | CqlValue::Uuid(_)
        | CqlValue::Timeuuid(_)
        | CqlValue::Date(_)
        | CqlValue::Time(_)
        | CqlValue::Timestamp(_) => Value::String(value.to_cql_literal()),
        CqlValue::List(items) | CqlValue::Set(items) => {
            Value::Array(items.iter().map(value_to_serde_json).collect())
        }
        CqlValue::Map(entries) => {
            let mut object = serde_json::Map::new();
            for (key, item) in entries {
                object.insert(key.to_cql_literal(), value_to_serde_json(item));
            }
            Value::Object(object)
        }
        CqlValue::Tuple(fields) => Value::Array(
            fields
                .iter()
                .map(|field| field.as_ref().map(value_to_serde_json).unwrap_or(Value::Null))
                .collect(),
        ),
        CqlValue::Udt(fields) => {
            let mut object = serde_json::Map::new();
            for (name, item) in fields {
                object.insert(
                    name.clone(),
                    item.as_ref().map(value_to_serde_json).unwrap_or(Value::Null),
                );
            }
            Value::Object(object)
        }
    }
}

// ---------------------------------------------------------------------------
// Store access
// ---------------------------------------------------------------------------

/// Everything the executor needs from the engine.
pub trait TableAccess {
    fn store(&self, keyspace: &str, table: &str) -> Result<Arc<TableStore>>;
    /// Default write timestamp, microseconds since the Unix epoch.
    fn timestamp(&self) -> i64;
    /// Current wall-clock time in milliseconds.
    fn now_ms(&self) -> i64;

    /// Called after one partition was read from the local store.
    ///
    /// The engine uses this to enforce read consistency and to run read repair
    /// against stale replicas. The default implementation does nothing, so
    /// executors built on a bare store keep working.
    fn on_partition_read(
        &self,
        _keyspace: &str,
        _table: &str,
        _key: &[u8],
        _partition: &Partition,
        _consistency: Consistency,
    ) -> Result<()> {
        Ok(())
    }

    /// Read one partition from the local store (memtable + SSTable + catalog overlay).
    fn read_partition(
        &self,
        store: &Arc<TableStore>,
        key: &[u8],
        now: i64,
        include_tombstones: bool,
    ) -> Result<Option<Partition>> {
        store.read_partition(key, now, include_tombstones)
    }

    /// Whether row LWT compares are wired to the neutral commit path.
    fn commit_lwt_enabled(&self) -> bool {
        // See `CassandraEngine::row_durability` — LWT compares ride the commit
        // path only for the product namespace.
        false
    }
}

// ---------------------------------------------------------------------------
// Executor
// ---------------------------------------------------------------------------

pub struct Executor<'a> {
    pub schema: &'a Schema,
    pub access: &'a dyn TableAccess,
    pub keyspace: String,
    pub params: Params<'a>,
    pub now: i64,
    /// Consistency level for reads performed by this executor.
    pub consistency: Consistency,
}

impl<'a> Executor<'a> {
    pub fn new(
        schema: &'a Schema,
        access: &'a dyn TableAccess,
        keyspace: impl Into<String>,
        params: Params<'a>,
    ) -> Self {
        Self {
            schema,
            access,
            keyspace: keyspace.into(),
            params,
            now: now_ms(),
            consistency: Consistency::One,
        }
    }

    pub fn with_consistency(mut self, consistency: Consistency) -> Self {
        self.consistency = consistency;
        self
    }

    // -- name resolution ---------------------------------------------------

    pub fn resolve_table(&self, r: &TableRef) -> Result<&'a Table> {
        let keyspace = r.keyspace.as_deref().unwrap_or(&self.keyspace);
        self.schema
            .table(keyspace, &r.name)
            .ok_or_else(|| CassandraError::Schema(crate::schema::SchemaError::TableNotFound(
                keyspace.to_string(),
                r.name.clone(),
            )))
    }

    // -- value evaluation --------------------------------------------------

    /// Evaluate an expression against a declared type. `None` means `null`.
    pub fn eval(&self, expr: &Expr, ty: &CqlType) -> Result<Option<CqlValue>> {
        match expr {
            Expr::Null => Ok(None),
            Expr::Text(s) => self.text_literal(s, ty).map(Some),
            Expr::Bare(s) => CqlValue::parse_literal(ty, s)
                .map(Some)
                .map_err(|e| invalid_literal(ty, s, e)),
            Expr::Blob(bytes) => {
                let v = CqlValue::Blob(bytes.clone());
                v.clone().validate(ty).map_err(|e| {
                    CassandraError::Invalid(format!("Invalid blob literal: {e}"))
                })?;
                Ok(Some(v))
            }
            Expr::BindMarker { position, .. } => self.params.get(*position, ty),
            Expr::List(items) => {
                let elem = match ty.unfrozen() {
                    CqlType::List(t) | CqlType::Set(t) | CqlType::Frozen(t) => (**t).clone(),
                    other => {
                        return Err(CassandraError::Invalid(format!(
                            "Invalid list literal for column of type {}",
                            other.cql_name()
                        )))
                    }
                };
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    let v = self
                        .eval(item, &elem)?
                        .ok_or_else(|| CassandraError::Invalid("null is not supported inside collections".into()))?;
                    out.push(v);
                }
                let v = if matches!(ty.unfrozen(), CqlType::Set(_)) {
                    let mut set = out;
                    set.sort_by(|a, b| a.cmp_total(b));
                    set.dedup();
                    CqlValue::Set(set)
                } else {
                    CqlValue::List(out)
                };
                Ok(Some(v))
            }
            Expr::Set(items) => {
                let elem = match ty.unfrozen() {
                    CqlType::Set(t) | CqlType::List(t) => (**t).clone(),
                    other => {
                        return Err(CassandraError::Invalid(format!(
                            "Invalid set literal for column of type {}",
                            other.cql_name()
                        )))
                    }
                };
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(self.eval(item, &elem)?.ok_or_else(|| {
                        CassandraError::Invalid("null is not supported inside collections".into())
                    })?);
                }
                out.sort_by(|a, b| a.cmp_total(b));
                out.dedup();
                Ok(Some(CqlValue::Set(out)))
            }
            Expr::Map(entries) => {
                let (kt, vt) = match ty.unfrozen() {
                    CqlType::Map(k, v) => ((**k).clone(), (**v).clone()),
                    other => {
                        return Err(CassandraError::Invalid(format!(
                            "Invalid map literal for column of type {}",
                            other.cql_name()
                        )))
                    }
                };
                let mut out = Vec::with_capacity(entries.len());
                for (k, v) in entries {
                    let key = self.eval(k, &kt)?.ok_or_else(|| {
                        CassandraError::Invalid("null is not supported as a map key".into())
                    })?;
                    let value = self.eval(v, &vt)?.ok_or_else(|| {
                        CassandraError::Invalid("null is not supported inside collections".into())
                    })?;
                    out.push((key, value));
                }
                out.sort_by(|a, b| a.0.cmp_total(&b.0));
                Ok(Some(CqlValue::Map(out)))
            }
            Expr::Tuple(items) => {
                let types = match ty.unfrozen() {
                    CqlType::Tuple(t) => t.clone(),
                    other => {
                        return Err(CassandraError::Invalid(format!(
                            "Invalid tuple literal for column of type {}",
                            other.cql_name()
                        )))
                    }
                };
                if items.len() > types.len() {
                    return Err(CassandraError::Invalid(format!(
                        "Invalid tuple literal: expected at most {} values, got {}",
                        types.len(),
                        items.len()
                    )));
                }
                let mut out = Vec::with_capacity(types.len());
                for (idx, t) in types.iter().enumerate() {
                    match items.get(idx) {
                        Some(e) => out.push(self.eval(e, t)?),
                        None => out.push(None),
                    }
                }
                Ok(Some(CqlValue::Tuple(out)))
            }
            Expr::Udt(fields) => {
                let declared = match ty.unfrozen() {
                    CqlType::Udt { fields, .. } => fields.clone(),
                    other => {
                        return Err(CassandraError::Invalid(format!(
                            "Invalid UDT literal for column of type {}",
                            other.cql_name()
                        )))
                    }
                };
                let mut values: Vec<(String, Option<CqlValue>)> =
                    declared.iter().map(|(n, _)| (n.clone(), None)).collect();
                for (name, expr) in fields {
                    let Some(pos) = declared.iter().position(|(n, _)| n == name) else {
                        return Err(CassandraError::Invalid(format!(
                            "Unknown field `{name}` in user type"
                        )));
                    };
                    values[pos].1 = self.eval(expr, &declared[pos].1)?;
                }
                Ok(Some(CqlValue::Udt(values)))
            }
            Expr::Function { name, args } => self.call_function(name, args, ty).map(Some),
            Expr::Unary { .. } | Expr::Binary { .. } => Err(CassandraError::Invalid(
                "arithmetic is only supported in counter updates".into(),
            )),
            Expr::Column(name) => Err(CassandraError::Invalid(format!(
                "Column `{name}` is not allowed in this context"
            ))),
        }
    }

    fn text_literal(&self, s: &str, ty: &CqlType) -> Result<CqlValue> {
        match ty.unfrozen() {
            CqlType::Text => Ok(CqlValue::Text(s.to_string())),
            CqlType::Ascii => Ok(CqlValue::Ascii(s.to_string())),
            other => {
                let quoted = format!("'{}'", s.replace('\'', "''"));
                CqlValue::parse_literal(other, &quoted)
                    .or_else(|_| CqlValue::parse_literal(other, s))
                    .map_err(|e| invalid_literal(ty, s, e))
            }
        }
    }

    fn call_function(&self, name: &str, args: &[Expr], ty: &CqlType) -> Result<CqlValue> {
        let lower = name.to_ascii_lowercase();
        match lower.as_str() {
            "now" | "currenttimestamp" => {
                let ms = self.now;
                Ok(match ty.unfrozen() {
                    CqlType::Timestamp => CqlValue::Timestamp(ms),
                    CqlType::Timeuuid => CqlValue::Timeuuid(timeuuid_for(ms as u64)),
                    CqlType::Date => CqlValue::Date(date_days(ms)),
                    other => {
                        return Err(CassandraError::Invalid(format!(
                            "now() is not valid for type {}",
                            other.cql_name()
                        )))
                    }
                })
            }
            "currentdate" => Ok(CqlValue::Date(date_days(self.now))),
            "currenttime" => Ok(CqlValue::Time(
                (self.now.rem_euclid(86_400_000)) * 1_000_000,
            )),
            "uuid" => {
                let v = uuid_v4();
                Ok(match ty.unfrozen() {
                    CqlType::Timeuuid => CqlValue::Timeuuid(v),
                    _ => CqlValue::Uuid(v),
                })
            }
            "mintimeuuid" | "maxtimeuuid" => {
                let ms = match args.first() {
                    Some(e) => match self.eval(e, &CqlType::Timestamp)? {
                        Some(CqlValue::Timestamp(ms)) => ms,
                        _ => return Err(CassandraError::Invalid("expected a timestamp".into())),
                    },
                    None => self.now,
                };
                let mut v = timeuuid_for(ms as u64);
                if lower == "maxtimeuuid" {
                    v |= 0x3fff_ffff_ffff;
                } else {
                    v &= !0x3fff_ffff_ffff;
                    v |= 0x8000_0000_0000;
                }
                Ok(CqlValue::Timeuuid(v))
            }
            "totimestamp" => {
                let arg = args.first().ok_or_else(|| {
                    CassandraError::Invalid("toTimestamp requires one argument".into())
                })?;
                match self.eval(arg, &CqlType::Timestamp)? {
                    Some(CqlValue::Timestamp(ms)) => Ok(CqlValue::Timestamp(ms)),
                    Some(CqlValue::Timeuuid(v)) => Ok(CqlValue::Timestamp(timeuuid_millis(v) as i64)),
                    _ => Err(CassandraError::Invalid(
                        "toTimestamp requires a timestamp or timeuuid".into(),
                    )),
                }
            }
            "tounixtimestamp" => {
                let arg = args.first().ok_or_else(|| {
                    CassandraError::Invalid("toUnixTimestamp requires one argument".into())
                })?;
                match self.eval(arg, &CqlType::Timestamp)? {
                    Some(CqlValue::Timestamp(ms)) => Ok(CqlValue::Bigint(ms / 1000)),
                    Some(CqlValue::Timeuuid(v)) => {
                        Ok(CqlValue::Bigint(timeuuid_millis(v) as i64 / 1000))
                    }
                    _ => Err(CassandraError::Invalid(
                        "toUnixTimestamp requires a timestamp or timeuuid".into(),
                    )),
                }
            }
            "dateof" => {
                let arg = args.first().ok_or_else(|| {
                    CassandraError::Invalid("dateOf requires one argument".into())
                })?;
                match self.eval(arg, &CqlType::Timeuuid)? {
                    Some(CqlValue::Timeuuid(v)) => {
                        Ok(CqlValue::Timestamp(timeuuid_millis(v) as i64))
                    }
                    _ => Err(CassandraError::Invalid("dateOf requires a timeuuid".into())),
                }
            }
            "unixtimestampof" => {
                let arg = args.first().ok_or_else(|| {
                    CassandraError::Invalid("unixTimestampOf requires one argument".into())
                })?;
                match self.eval(arg, &CqlType::Timeuuid)? {
                    Some(CqlValue::Timeuuid(v)) => {
                        Ok(CqlValue::Bigint(timeuuid_millis(v) as i64 / 1000))
                    }
                    _ => Err(CassandraError::Invalid(
                        "unixTimestampOf requires a timeuuid".into(),
                    )),
                }
            }
            "blobastext" => {
                let arg = args.first().ok_or_else(|| {
                    CassandraError::Invalid("blobAsText requires one argument".into())
                })?;
                match self.eval(arg, &CqlType::Blob)? {
                    Some(CqlValue::Blob(b)) => String::from_utf8(b)
                        .map(CqlValue::Text)
                        .map_err(|_| CassandraError::Invalid("blob is not valid UTF-8".into())),
                    _ => Err(CassandraError::Invalid("blobAsText requires a blob".into())),
                }
            }
            "textasblob" => {
                let arg = args.first().ok_or_else(|| {
                    CassandraError::Invalid("textAsBlob requires one argument".into())
                })?;
                match self.eval(arg, &CqlType::Text)? {
                    Some(CqlValue::Text(s)) | Some(CqlValue::Ascii(s)) => {
                        Ok(CqlValue::Blob(s.into_bytes()))
                    }
                    _ => Err(CassandraError::Invalid("textAsBlob requires text".into())),
                }
            }
            "tojson" => {
                let arg = args.first().ok_or_else(|| {
                    CassandraError::Invalid("toJson requires one argument".into())
                })?;
                let v = self.eval(arg, ty)?;
                Ok(CqlValue::Text(match v {
                    Some(v) => value_to_json(&v),
                    None => "null".into(),
                }))
            }
            other => Err(CassandraError::Invalid(format!(
                "Unknown function '{other}'"
            ))),
        }
    }

    fn statement_timestamp(&self, expr: &Option<Expr>) -> Result<i64> {
        match expr {
            Some(e) => match self.eval(e, &CqlType::Bigint)? {
                Some(CqlValue::Bigint(v)) => Ok(v),
                Some(CqlValue::Timestamp(v)) => Ok(v * 1000),
                _ => Err(CassandraError::Invalid(
                    "USING TIMESTAMP expects an integer (microseconds)".into(),
                )),
            },
            None => Ok(self.access.timestamp()),
        }
    }

    fn statement_ttl(&self, expr: &Option<Expr>, table: &Table) -> Result<Option<i64>> {
        let seconds = match expr {
            Some(e) => match self.eval(e, &CqlType::Int)? {
                Some(CqlValue::Int(v)) if v > 0 => v as i64,
                _ => {
                    return Err(CassandraError::Invalid(
                        "USING TTL expects a positive integer".into(),
                    ))
                }
            },
            None => table.options.default_ttl as i64,
        };
        if seconds <= 0 {
            return Ok(None);
        }
        Ok(Some(self.now + seconds * 1000))
    }

    // -- key extraction ----------------------------------------------------

    /// Split `WHERE` relations into key equality/IN/range sets.
    pub(crate) fn key_restrictions(
        &self,
        table: &Table,
        relations: &[Relation],
    ) -> Result<KeyRestrictions> {
        let mut out = KeyRestrictions::default();
        for rel in relations {
            if rel.token {
                let ty = CqlType::Bigint;
                let value = self
                    .eval(&rel.value, &ty)?
                    .and_then(|v| match v {
                        CqlValue::Bigint(v) => Some(v),
                        _ => None,
                    })
                    .ok_or_else(|| {
                        CassandraError::Invalid("token() bounds must be integers".into())
                    })?;
                out.token.push((rel.op, value));
                if let Some((op, expr)) = &rel.token_end {
                    let v = self
                        .eval(expr, &ty)?
                        .and_then(|v| match v {
                            CqlValue::Bigint(v) => Some(v),
                            _ => None,
                        })
                        .ok_or_else(|| {
                            CassandraError::Invalid("token() bounds must be integers".into())
                        })?;
                    out.token.push((*op, v));
                }
                continue;
            }
            let Some(column) = table.column(&rel.column) else {
                return Err(CassandraError::Schema(
                    crate::schema::SchemaError::ColumnNotFound(rel.column.clone()),
                ));
            };
            let ty = column.ty.clone();
            match rel.op {
                CompareOp::Eq => {
                    let v = self.eval_required(&rel.value, &ty, &rel.column)?;
                    out.eq.insert(rel.column.clone(), v);
                }
                CompareOp::In => {
                    let mut values = Vec::with_capacity(rel.values.len());
                    for e in &rel.values {
                        values.push(self.eval_required(e, &ty, &rel.column)?);
                    }
                    out.in_values.insert(rel.column.clone(), values);
                }
                CompareOp::Contains | CompareOp::ContainsKey => {
                    let elem_ty = match (&rel.op, ty.unfrozen()) {
                        (CompareOp::Contains, CqlType::List(t) | CqlType::Set(t)) => (**t).clone(),
                        (CompareOp::Contains, CqlType::Map(_, v)) => (**v).clone(),
                        (CompareOp::ContainsKey, CqlType::Map(k, _)) => (**k).clone(),
                        _ => {
                            return Err(CassandraError::Invalid(format!(
                                "CONTAINS is not supported on column of type {}",
                                ty.cql_name()
                            )))
                        }
                    };
                    let v = self.eval_required(&rel.value, &elem_ty, &rel.column)?;
                    out.contains.push((rel.column.clone(), rel.op, v));
                }
                other => {
                    let v = self.eval_required(&rel.value, &ty, &rel.column)?;
                    out.range.push((rel.column.clone(), other, v));
                }
            }
        }
        Ok(out)
    }

    fn eval_required(&self, expr: &Expr, ty: &CqlType, column: &str) -> Result<CqlValue> {
        self.eval(expr, ty)?.ok_or_else(|| {
            CassandraError::Invalid(format!("Invalid null value for column {column}"))
        })
    }

    /// Build the partition key and per-row clustering keys addressed by `WHERE`.
    fn address_partitions(
        &self,
        table: &Table,
        keys: &KeyRestrictions,
    ) -> Result<Vec<BTreeMap<String, CqlValue>>> {
        // IN is only accepted on the last partition-key column.
        let mut per_column: Vec<Vec<CqlValue>> = Vec::new();
        let mut last_in_index = None;
        for (idx, name) in table.partition_key.iter().enumerate() {
            if let Some(v) = keys.eq.get(name) {
                per_column.push(vec![v.clone()]);
            } else if let Some(values) = keys.in_values.get(name) {
                if idx + 1 != table.partition_key.len() {
                    return Err(CassandraError::Invalid(
                        "IN restrictions are only supported on the last partition key column".into(),
                    ));
                }
                last_in_index = Some(idx);
                per_column.push(values.clone());
            } else {
                return Err(CassandraError::Invalid(
                    "Some partition key parts are missing".into(),
                ));
            }
        }
        let _ = last_in_index;
        let mut out = Vec::new();
        let mut idx = vec![0usize; per_column.len()];
        loop {
            let mut row = BTreeMap::new();
            for (i, name) in table.partition_key.iter().enumerate() {
                row.insert(name.clone(), per_column[i][idx[i]].clone());
            }
            out.push(row);
            // odometer
            let mut carry = true;
            for i in (0..idx.len()).rev() {
                if !carry {
                    break;
                }
                idx[i] += 1;
                if idx[i] < per_column[i].len() {
                    carry = false;
                } else {
                    idx[i] = 0;
                }
            }
            if carry {
                break;
            }
        }
        Ok(out)
    }

    // -- SELECT ------------------------------------------------------------

    pub fn select(&self, s: &SelectStatement, opts: &SelectOptions) -> Result<ExecResult> {
        let table = self.resolve_table(&s.table)?;
        let keys = self.key_restrictions(table, &s.where_clause)?;
        self.check_filtering(table, &keys, s.allow_filtering)?;
        let store = self.access.store(&table.keyspace, &table.name)?;
        let now = self.access.now_ms();

        if s.order_by.iter().any(|(c, _)| {
            !table
                .column(c)
                .is_some_and(|col| col.kind == ColumnKind::Clustering)
        }) {
            return Err(CassandraError::Invalid(
                "ORDER BY is only supported on clustering columns".into(),
            ));
        }

        let is_aggregate = s.items.iter().any(SelectItem::is_aggregate);
        if is_aggregate {
            // FR-CNP-031: a single aggregate row cannot be paged by bytes; the
            // budget is refused rather than ignored.
            if opts.page_size_bytes.is_some() {
                return Err(CassandraError::Invalid(
                    "Paging in bytes cannot be specified for aggregation queries".into(),
                ));
            }
            let rows = self.collect_rows(table, &store, &keys, now, usize::MAX)?;
            return self.aggregate(table, s, &keys, rows, opts);
        }
        // INV-006: byte-budgeted paging streams candidate rows from the store
        // and stops as soon as the first page (plus one look-ahead row) is
        // known, instead of materializing the full matching set first.
        if opts.page_size_bytes.is_some() {
            return self.select_byte_paged(table, s, &keys, &store, now, opts);
        }
        // Row-count paging streams matching rows and keeps only the current
        // page. An offset token still skips earlier matches, but those rows are
        // not retained, so a later page does not grow with the skipped prefix
        // (`031` INV-006).
        if opts.page_size.is_some() {
            return self.select_row_paged(table, s, &keys, &store, now, opts);
        }
        if s.limit.is_some() {
            return self.select_limit_streamed(table, s, &keys, &store, now, opts);
        }
        let rows = self.collect_rows(table, &store, &keys, now, usize::MAX)?;

        // Filter, de-duplicate for DISTINCT and apply ORDER BY on rows (which
        // arrive in ring order) before projecting. Rows are owned so each
        // source row can be dropped as soon as it is projected (`031` INV-006).
        let mut selected: Vec<Row> = Vec::new();
        let mut seen_partitions = BTreeSet::new();
        for row in rows {
            if !self.row_matches(table, &row, &keys)? {
                continue;
            }
            if s.distinct && !seen_partitions.insert(row.partition.clone()) {
                continue;
            }
            selected.push(row);
        }
        if reverse_ordering(table, &s.order_by) {
            selected.reverse();
        }

        // Per-partition limits are applied per partition group.
        if let Some(limit) = &s.per_partition_limit {
            let limit = self.limit_value(limit)?;
            let mut counts: BTreeMap<Vec<u8>, usize> = BTreeMap::new();
            selected.retain(|row| {
                let count = counts.entry(row.partition.clone()).or_insert(0);
                if *count < limit {
                    *count += 1;
                    true
                } else {
                    false
                }
            });
        }

        let mut projected = Vec::with_capacity(selected.len());
        for row in selected {
            projected.push(self.project(table, s, &row)?);
        }

        let total_limit = match &s.limit {
            Some(e) => Some(self.limit_value(e)?),
            None => None,
        };
        let limit = min_opt(total_limit, opts.limit);
        self.finish_rows(
            table,
            &s.items,
            s.json,
            projected,
            keyspace_of(&self.keyspace, table),
            limit,
            opts,
        )
    }

    /// Visit materialized rows in ring order (or the reverse when `reverse`),
    /// stopping as soon as `visit` returns `Ok(false)`. Unlike [`Self::collect_rows`]
    /// this never holds the whole matching set in memory.
    fn for_each_row(
        &self,
        table: &Table,
        store: &Arc<TableStore>,
        keys: &KeyRestrictions,
        now: i64,
        reverse: bool,
        key_page: usize,
        max_partitions: Option<usize>,
        visit: &mut dyn FnMut(Row) -> Result<bool>,
    ) -> Result<()> {
        let mut partitions_touched = 0usize;
        let visit_partition = |pk: Vec<u8>,
                                   partition: Partition,
                                   visit: &mut dyn FnMut(Row) -> Result<bool>|
         -> Result<bool> {
            if !self.token_allowed(table, &partition, &pk, keys) {
                return Ok(true);
            }
            let mut rows = materialize(table, &pk, &partition, now);
            if reverse {
                rows.reverse();
            }
            for row in rows {
                if !visit(row)? {
                    return Ok(false);
                }
            }
            Ok(true)
        };
        if keys.eq.contains_key(&table.partition_key[0])
            || keys
                .in_values
                .contains_key(table.partition_key.last().expect("partition key"))
        {
            let mut addresses = self.address_partitions(table, keys)?;
            if reverse {
                addresses.reverse();
            }
            for address in addresses {
                if max_partitions.is_some_and(|max| partitions_touched >= max) {
                    break;
                }
                let pk = keys::encode_partition_key(table, &address);
                partitions_touched += 1;
                if let Some(partition) =
                    self.access.read_partition(store, &pk, now, false)?
                {
                    self.access.on_partition_read(
                        &table.keyspace,
                        &table.name,
                        &pk,
                        &partition,
                        self.consistency,
                    )?;
                    if !visit_partition(pk, partition, visit)? {
                        break;
                    }
                }
            }
            return Ok(());
        }
        // Page partition keys so a SELECT/page never materializes the full key
        // vector (`031` INV-006). The visitor still stops at the row budget.
        let mut cursor: Option<Vec<u8>> = None;
        loop {
            let batch = if reverse {
                store.partition_keys_before(cursor.as_deref(), key_page)
            } else {
                store.partition_keys_after(cursor.as_deref(), key_page)
            };
            if batch.is_empty() {
                break;
            }
            let mut stop = false;
            for pk in batch {
                if max_partitions.is_some_and(|max| partitions_touched >= max) {
                    stop = true;
                    break;
                }
                cursor = Some(pk.clone());
                partitions_touched += 1;
                let Some(partition) = self.access.read_partition(store, &pk, now, false)?
                else {
                    continue;
                };
                self.access.on_partition_read(
                    &table.keyspace,
                    &table.name,
                    &pk,
                    &partition,
                    self.consistency,
                )?;
                if !visit_partition(pk, partition, visit)? {
                    stop = true;
                    break;
                }
            }
            if stop {
                break;
            }
        }
        Ok(())
    }

    /// Byte-budgeted `SELECT` (`Page_size_in_bytes`, INV-006). Rows are
    /// filtered, de-duplicated, projected and counted as they stream out of the
    /// store; collection stops at the page boundary (plus one look-ahead row).
    fn select_byte_paged(
        &self,
        table: &Table,
        s: &SelectStatement,
        keys: &KeyRestrictions,
        store: &Arc<TableStore>,
        now: i64,
        opts: &SelectOptions,
    ) -> Result<ExecResult> {
        let budget = opts.page_size_bytes.expect("byte paging");
        let offset = match &opts.paging_state {
            Some(state) => decode_paging_state(state)?,
            None => 0,
        };
        let total_limit = match &s.limit {
            Some(e) => Some(self.limit_value(e)?),
            None => None,
        };
        let limit = min_opt(total_limit, opts.limit);
        let max_rows = limit.unwrap_or(usize::MAX);
        let per_partition_limit = match &s.per_partition_limit {
            Some(e) => Some(self.limit_value(e)?),
            None => None,
        };
        let keyspace = keyspace_of(&self.keyspace, table);
        let specs = if s.json {
            vec![ColumnSpec::new(&keyspace, &table.name, "[json]", CqlType::Text)]
        } else {
            self.output_columns(table, &s.items, &keyspace)
        };
        let json_columns = if s.json {
            self.json_columns(table, &s.items)
        } else {
            Vec::new()
        };
        let mut set = RowSet::empty(specs);
        let mut seen_partitions = BTreeSet::new();
        let mut per_partition_counts: BTreeMap<Vec<u8>, usize> = BTreeMap::new();
        let mut skipped = 0usize;
        let mut emitted = 0usize;
        let mut used_bytes = 0usize;
        let mut truncated = false;
        let reverse = reverse_ordering(table, &s.order_by);
        self.for_each_row(table, store, keys, now, reverse, 256, None, &mut |row| {
            if !self.row_matches(table, &row, keys)? {
                return Ok(true);
            }
            if s.distinct && !seen_partitions.insert(row.partition.clone()) {
                return Ok(true);
            }
            if let Some(per) = per_partition_limit {
                let count = per_partition_counts.entry(row.partition.clone()).or_insert(0);
                if *count >= per {
                    return Ok(true);
                }
                *count += 1;
            }
            if skipped < offset {
                skipped += 1;
                return Ok(true);
            }
            if emitted >= max_rows {
                truncated = true;
                return Ok(false);
            }
            let values = self.project(table, s, &row)?;
            let cells = if s.json {
                let mut object = serde_json::Map::new();
                for (col, value) in json_columns.iter().zip(values) {
                    object.insert(
                        col.clone(),
                        json_from_cell(&value, table.column_type(col).unwrap()),
                    );
                }
                let text = serde_json::Value::Object(object).to_string();
                vec![Some(encode_value(
                    &CqlType::Text,
                    &CqlValue::Text(text),
                )?)]
            } else {
                values
            };
            let row_bytes: usize = cells
                .iter()
                .map(|cell| 4 + cell.as_ref().map_or(0, Vec::len))
                .sum();
            if emitted > 0 && used_bytes.saturating_add(row_bytes) > budget {
                truncated = true;
                return Ok(false);
            }
            used_bytes = used_bytes.saturating_add(row_bytes);
            set.push_row(cells);
            emitted += 1;
            Ok(true)
        })?;
        if skipped < offset {
            return Err(CassandraError::Invalid("Invalid paging state".into()));
        }
        if truncated {
            let next = offset.saturating_add(emitted);
            set.paging_state = Some(next.to_be_bytes().to_vec());
        }
        Ok(ExecResult::Rows(set))
    }

    /// `SELECT ... LIMIT n` without protocol paging streams matches until `n`
    /// rows are projected and does not retain the rest (`031` INV-006).
    fn select_limit_streamed(
        &self,
        table: &Table,
        s: &SelectStatement,
        keys: &KeyRestrictions,
        store: &Arc<TableStore>,
        now: i64,
        opts: &SelectOptions,
    ) -> Result<ExecResult> {
        let total_limit = match &s.limit {
            Some(e) => Some(self.limit_value(e)?),
            None => None,
        };
        let effective = min_opt(total_limit, opts.limit).unwrap_or(usize::MAX);
        let per_partition_limit = match &s.per_partition_limit {
            Some(e) => Some(self.limit_value(e)?),
            None => None,
        };
        let keyspace = keyspace_of(&self.keyspace, table);
        let specs = if s.json {
            vec![ColumnSpec::new(&keyspace, &table.name, "[json]", CqlType::Text)]
        } else {
            self.output_columns(table, &s.items, &keyspace)
        };
        let json_columns = if s.json {
            self.json_columns(table, &s.items)
        } else {
            Vec::new()
        };
        let mut set = RowSet::empty(specs);
        let mut seen_partitions = BTreeSet::new();
        let mut per_partition_counts: BTreeMap<Vec<u8>, usize> = BTreeMap::new();
        let mut emitted = 0usize;
        let reverse = reverse_ordering(table, &s.order_by);
        let key_page = effective.saturating_add(1).clamp(1, 256);
        let max_partitions = Some(effective);
        self.for_each_row(
            table,
            store,
            keys,
            now,
            reverse,
            key_page,
            max_partitions,
            &mut |row| {
            if !self.row_matches(table, &row, keys)? {
                return Ok(true);
            }
            if s.distinct && !seen_partitions.insert(row.partition.clone()) {
                return Ok(true);
            }
            if let Some(per) = per_partition_limit {
                let count = per_partition_counts.entry(row.partition.clone()).or_insert(0);
                if *count >= per {
                    return Ok(true);
                }
                *count += 1;
            }
            if emitted >= effective {
                return Ok(false);
            }
            let values = self.project(table, s, &row)?;
            let cells = if s.json {
                let mut object = serde_json::Map::new();
                for (col, value) in json_columns.iter().zip(values) {
                    object.insert(
                        col.clone(),
                        json_from_cell(&value, table.column_type(col).unwrap()),
                    );
                }
                let text = serde_json::Value::Object(object).to_string();
                vec![Some(encode_value(
                    &CqlType::Text,
                    &CqlValue::Text(text),
                )?)]
            } else {
                values
            };
            set.push_row(cells);
            emitted += 1;
            Ok(true)
        })?;
        Ok(ExecResult::Rows(set))
    }

    /// Row-count `SELECT` page (`031` INV-006). Matching rows are filtered in
    /// scan order; the skipped prefix is not retained; collection stops after
    /// the page plus one look-ahead row.
    fn select_row_paged(
        &self,
        table: &Table,
        s: &SelectStatement,
        keys: &KeyRestrictions,
        store: &Arc<TableStore>,
        now: i64,
        opts: &SelectOptions,
    ) -> Result<ExecResult> {
        let offset = match &opts.paging_state {
            Some(state) => decode_paging_state(state)?,
            None => 0,
        };
        let page = opts.page_size.unwrap_or(usize::MAX);
        let total_limit = match &s.limit {
            Some(e) => Some(self.limit_value(e)?),
            None => None,
        };
        let effective = min_opt(total_limit, opts.limit)
            .unwrap_or(usize::MAX)
            .min(page);
        let per_partition_limit = match &s.per_partition_limit {
            Some(e) => Some(self.limit_value(e)?),
            None => None,
        };
        let keyspace = keyspace_of(&self.keyspace, table);
        let specs = if s.json {
            vec![ColumnSpec::new(&keyspace, &table.name, "[json]", CqlType::Text)]
        } else {
            self.output_columns(table, &s.items, &keyspace)
        };
        let json_columns = if s.json {
            self.json_columns(table, &s.items)
        } else {
            Vec::new()
        };
        let mut set = RowSet::empty(specs);
        let mut seen_partitions = BTreeSet::new();
        let mut per_partition_counts: BTreeMap<Vec<u8>, usize> = BTreeMap::new();
        let mut skipped = 0usize;
        let mut emitted = 0usize;
        let mut truncated = false;
        let reverse = reverse_ordering(table, &s.order_by);
        self.for_each_row(table, store, keys, now, reverse, 256, None, &mut |row| {
            if !self.row_matches(table, &row, keys)? {
                return Ok(true);
            }
            if s.distinct && !seen_partitions.insert(row.partition.clone()) {
                return Ok(true);
            }
            if let Some(per) = per_partition_limit {
                let count = per_partition_counts.entry(row.partition.clone()).or_insert(0);
                if *count >= per {
                    return Ok(true);
                }
                *count += 1;
            }
            if skipped < offset {
                skipped += 1;
                return Ok(true);
            }
            if emitted >= effective {
                truncated = true;
                return Ok(false);
            }
            let values = self.project(table, s, &row)?;
            let cells = if s.json {
                let mut object = serde_json::Map::new();
                for (col, value) in json_columns.iter().zip(values) {
                    object.insert(
                        col.clone(),
                        json_from_cell(&value, table.column_type(col).unwrap()),
                    );
                }
                let text = serde_json::Value::Object(object).to_string();
                vec![Some(encode_value(
                    &CqlType::Text,
                    &CqlValue::Text(text),
                )?)]
            } else {
                values
            };
            set.push_row(cells);
            emitted += 1;
            Ok(true)
        })?;
        if skipped < offset {
            return Err(CassandraError::Invalid("Invalid paging state".into()));
        }
        if truncated {
            let next = offset.saturating_add(emitted);
            set.paging_state = Some(next.to_be_bytes().to_vec());
        }
        Ok(ExecResult::Rows(set))
    }

    fn limit_value(&self, e: &Expr) -> Result<usize> {
        match self.eval(e, &CqlType::Int)? {
            Some(CqlValue::Int(v)) if v >= 0 => Ok(v as usize),
            _ => Err(CassandraError::Invalid(
                "LIMIT expects a non-negative integer".into(),
            )),
        }
    }

    fn check_filtering(
        &self,
        table: &Table,
        keys: &KeyRestrictions,
        allow_filtering: bool,
    ) -> Result<()> {
        if allow_filtering {
            return Ok(());
        }
        if !keys.token.is_empty() {
            return Ok(());
        }
        // A bare `SELECT ... FROM table` is a full scan and needs no
        // ALLOW FILTERING; any restriction that is not a key prefix does.
        if keys.eq.is_empty()
            && keys.in_values.is_empty()
            && keys.range.is_empty()
            && keys.contains.is_empty()
        {
            return Ok(());
        }
        let full_pk = table
            .partition_key
            .iter()
            .all(|c| keys.eq.contains_key(c) || keys.in_values.contains_key(c));
        if !full_pk {
            return Err(filtering_error());
        }
        let non_key = keys
            .range
            .iter()
            .map(|(c, _, _)| c)
            .chain(keys.contains.iter().map(|(c, _, _)| c))
            .filter(|c| {
                table
                    .column(c)
                    .is_some_and(|col| col.kind == ColumnKind::Regular || col.kind == ColumnKind::Static)
            })
            .any(|c| !table.indexes.values().any(|i| &i.column == c));
        if non_key {
            return Err(filtering_error());
        }
        Ok(())
    }

    /// Load candidate rows up to `max_rows` when paging is enabled (INV-006).
    fn collect_rows(
        &self,
        table: &Table,
        store: &Arc<TableStore>,
        keys: &KeyRestrictions,
        now: i64,
        max_rows: usize,
    ) -> Result<Vec<Row>> {
        let mut partitions: Vec<(Vec<u8>, Partition)> = Vec::new();
        if keys.eq.contains_key(&table.partition_key[0])
            || keys
                .in_values
                .contains_key(table.partition_key.last().expect("partition key"))
        {
            let addresses = self.address_partitions(table, keys)?;
            for address in addresses {
                let pk = keys::encode_partition_key(table, &address);
                if let Some(p) = self.access.read_partition(store, &pk, now, false)? {
                    self.access.on_partition_read(
                        &table.keyspace,
                        &table.name,
                        &pk,
                        &p,
                        self.consistency,
                    )?;
                    partitions.push((pk, p));
                }
            }
        } else if max_rows < usize::MAX {
            let mut out = Vec::new();
            let mut cursor: Option<Vec<u8>> = None;
            loop {
                if out.len() >= max_rows {
                    break;
                }
                let batch = store.partition_keys_after(cursor.as_deref(), max_rows.saturating_sub(out.len()).max(1));
                if batch.is_empty() {
                    break;
                }
                for pk in batch {
                    cursor = Some(pk.clone());
                    let Some(partition) =
                        self.access.read_partition(store, &pk, now, false)?
                    else {
                        continue;
                    };
                    self.access.on_partition_read(
                        &table.keyspace,
                        &table.name,
                        &pk,
                        &partition,
                        self.consistency,
                    )?;
                    if !self.token_allowed(table, &partition, &pk, keys) {
                        continue;
                    }
                    for row in materialize(table, &pk, &partition, now) {
                        out.push(row);
                        if out.len() >= max_rows {
                            break;
                        }
                    }
                    if out.len() >= max_rows {
                        break;
                    }
                }
            }
            return Ok(out);
        } else {
            // Unpaged SELECT walks partition keys in pages and projects each
            // partition immediately so the coordinator does not retain the
            // full table (`INV-006`). The client asked for every matching row,
            // so the result itself still grows with the match count.
            let mut out = Vec::new();
            let mut cursor: Option<Vec<u8>> = None;
            loop {
                let batch = store.partition_keys_after(cursor.as_deref(), 256);
                if batch.is_empty() {
                    break;
                }
                for pk in batch {
                    cursor = Some(pk.clone());
                    let Some(partition) =
                        self.access.read_partition(store, &pk, now, false)?
                    else {
                        continue;
                    };
                    self.access.on_partition_read(
                        &table.keyspace,
                        &table.name,
                        &pk,
                        &partition,
                        self.consistency,
                    )?;
                    if !self.token_allowed(table, &partition, &pk, keys) {
                        continue;
                    }
                    for row in materialize(table, &pk, &partition, now) {
                        out.push(row);
                        if out.len() >= max_rows {
                            return Ok(out);
                        }
                    }
                }
            }
            return Ok(out);
        }
        let mut out = Vec::new();
        'partitions: for (pk, partition) in partitions {
            if !self.token_allowed(table, &partition, &pk, keys) {
                continue;
            }
            for row in materialize(table, &pk, &partition, now) {
                out.push(row);
                if out.len() >= max_rows {
                    break 'partitions;
                }
            }
        }
        Ok(out)
    }

    fn token_allowed(
        &self,
        table: &Table,
        partition: &Partition,
        pk: &[u8],
        keys: &KeyRestrictions,
    ) -> bool {
        let _ = (table, partition, pk);
        if keys.token.is_empty() {
            return true;
        }
        // Token bounds are evaluated against the address column values, which
        // are stored as static cells.
        let Some(token) = keys::cassandra_token_from_partition(table, partition) else {
            return true;
        };
        keys.token.iter().all(|(op, bound)| match op {
            CompareOp::Gt => token > *bound,
            CompareOp::Gte => token >= *bound,
            CompareOp::Lt => token < *bound,
            CompareOp::Lte => token <= *bound,
            CompareOp::Eq => token == *bound,
            _ => true,
        })
    }

    fn row_matches(&self, table: &Table, row: &Row, keys: &KeyRestrictions) -> Result<bool> {
        for (column, op, value) in &keys.range {
            let Some(actual) = row.values.get(column) else {
                return Ok(false);
            };
            let ord = actual.cmp_total(value);
            let ok = match op {
                CompareOp::Lt => ord == Ordering::Less,
                CompareOp::Lte => ord != Ordering::Greater,
                CompareOp::Gt => ord == Ordering::Greater,
                CompareOp::Gte => ord != Ordering::Less,
                CompareOp::Ne => ord != Ordering::Equal,
                CompareOp::Like => match (actual, value) {
                    (CqlValue::Text(s), CqlValue::Text(pat)) => like(s, pat),
                    (CqlValue::Ascii(s), CqlValue::Ascii(pat)) => like(s, pat),
                    _ => false,
                },
                _ => true,
            };
            if !ok {
                return Ok(false);
            }
        }
        for (column, op, value) in &keys.contains {
            let Some(actual) = row.values.get(column) else {
                return Ok(false);
            };
            let ok = match (op, actual) {
                (CompareOp::Contains, CqlValue::List(items) | CqlValue::Set(items)) => {
                    items.iter().any(|v| v.cmp_total(value) == Ordering::Equal)
                }
                (CompareOp::Contains, CqlValue::Map(entries)) => {
                    entries.iter().any(|(_, v)| v.cmp_total(value) == Ordering::Equal)
                }
                (CompareOp::ContainsKey, CqlValue::Map(entries)) => {
                    entries.iter().any(|(k, _)| k.cmp_total(value) == Ordering::Equal)
                }
                _ => false,
            };
            if !ok {
                return Ok(false);
            }
        }
        for (column, values) in &keys.in_values {
            if table.partition_key.contains(column) {
                continue;
            }
            let Some(actual) = row.values.get(column) else {
                return Ok(false);
            };
            if !values.iter().any(|v| v.cmp_total(actual) == Ordering::Equal) {
                return Ok(false);
            }
        }
        for (column, expected) in &keys.eq {
            if table.partition_key.contains(column) {
                continue;
            }
            let Some(actual) = row.values.get(column) else {
                return Ok(false);
            };
            if actual.cmp_total(expected) != Ordering::Equal {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn project(
        &self,
        table: &Table,
        s: &SelectStatement,
        row: &Row,
    ) -> Result<Vec<Option<Vec<u8>>>> {
        let mut values = Vec::new();
        for item in &s.items {
            match item {
                SelectItem::All => {
                    for col in &table.columns {
                        values.push(self.encode_cell(col, row));
                    }
                }
                SelectItem::Column(name) => {
                    let col = self.column_or_err(table, name)?;
                    values.push(self.encode_cell(col, row));
                }
                SelectItem::Aliased { expr, .. } => match expr {
                    Expr::Function { name, args } => {
                        let value = self.call_function(name, args, &CqlType::Text)?;
                        values.push(Some(encode_value(&CqlType::Text, &value)?));
                    }
                    _ => values.push(None),
                },
                SelectItem::Writetime(name) => {
                    values.push(row.ts.get(name).map(|ts| ts.to_be_bytes().to_vec()))
                }
                SelectItem::Ttl(name) => {
                    let remaining = row
                        .expires
                        .get(name)
                        .map(|at| ((*at - self.access.now_ms()).max(0) / 1000) as i32);
                    values.push(remaining.map(|v| v.to_be_bytes().to_vec()))
                }
                SelectItem::Aggregate { .. } => {
                    return Err(CassandraError::Invalid(
                        "aggregate functions must be used on their own".into(),
                    ))
                }
            }
        }
        Ok(values)
    }

    fn encode_cell(&self, col: &Column, row: &Row) -> Option<Vec<u8>> {
        let value = row.values.get(&col.name)?;
        encode_value(&col.ty, value).ok()
    }

    fn column_or_err<'t>(&self, table: &'t Table, name: &str) -> Result<&'t Column> {
        table.column(name).ok_or_else(|| {
            CassandraError::Schema(crate::schema::SchemaError::ColumnNotFound(name.to_string()))
        })
    }

    fn finish_rows(
        &self,
        table: &Table,
        items: &[SelectItem],
        json: bool,
        projected: Vec<Vec<Option<Vec<u8>>>>,
        keyspace: &str,
        limit: Option<usize>,
        opts: &SelectOptions,
    ) -> Result<ExecResult> {
        let specs = if json {
            vec![ColumnSpec::new(keyspace, &table.name, "[json]", CqlType::Text)]
        } else {
            self.output_columns(table, items, keyspace)
        };
        let mut set = RowSet::empty(specs);
        if json {
            for values in projected {
                let mut object = serde_json::Map::new();
                for (col, value) in self.json_columns(table, items).iter().zip(values) {
                    object.insert(
                        col.clone(),
                        json_from_cell(&value, table.column_type(col).unwrap()),
                    );
                }
                let text = serde_json::Value::Object(object).to_string();
                set.push_row(vec![Some(encode_value(&CqlType::Text, &CqlValue::Text(text))?)]);
            }
            set = self.page(set, limit, opts)?;
            return Ok(ExecResult::Rows(set));
        }
        for values in projected {
            set.push_row(values);
        }
        set = self.page(set, limit, opts)?;
        Ok(ExecResult::Rows(set))
    }

    fn json_columns(&self, table: &Table, items: &[SelectItem]) -> Vec<String> {
        let mut out = Vec::new();
        for item in items {
            match item {
                SelectItem::All => out.extend(table.columns.iter().map(|c| c.name.clone())),
                SelectItem::Column(name) => out.push(name.clone()),
                SelectItem::Aliased { alias, .. } => out.push(alias.clone()),
                SelectItem::Writetime(name) => out.push(format!("writetime({name})")),
                SelectItem::Ttl(name) => out.push(format!("ttl({name})")),
                SelectItem::Aggregate { .. } => {}
            }
        }
        out
    }

    /// Result columns of a `SELECT`, used for PREPARE metadata.
    pub fn select_columns(&self, s: &SelectStatement) -> Result<Vec<ColumnSpec>> {
        let table = self.resolve_table(&s.table)?;
        if s.json {
            return Ok(vec![ColumnSpec::new(
                &table.keyspace,
                &table.name,
                "[json]",
                CqlType::Text,
            )]);
        }
        // Prepared result metadata must name the table's keyspace, matching
        // what `select` reports at execution time.
        Ok(self.output_columns(table, &s.items, keyspace_of(&self.keyspace, table)))
    }

    fn output_columns(&self, table: &Table, items: &[SelectItem], keyspace: &str) -> Vec<ColumnSpec> {
        let mut out = Vec::new();
        for item in items {
            match item {
                SelectItem::All => {
                    for col in &table.columns {
                        out.push(ColumnSpec::new(keyspace, &table.name, &col.name, col.ty.clone()));
                    }
                }
                SelectItem::Column(name) => {
                    if let Some(col) = table.column(name) {
                        out.push(ColumnSpec::new(keyspace, &table.name, &col.name, col.ty.clone()));
                    }
                }
                SelectItem::Aliased { expr, alias } => {
                    let ty = match expr {
                        Expr::Function { name, .. } if name.eq_ignore_ascii_case("tojson") => {
                            CqlType::Text
                        }
                        _ => CqlType::Text,
                    };
                    out.push(ColumnSpec::new(keyspace, &table.name, alias, ty));
                }
                SelectItem::Writetime(name) => out.push(ColumnSpec::new(
                    keyspace,
                    &table.name,
                    &format!("writetime({name})"),
                    CqlType::Bigint,
                )),
                SelectItem::Ttl(name) => out.push(ColumnSpec::new(
                    keyspace,
                    &table.name,
                    &format!("ttl({name})"),
                    CqlType::Int,
                )),
                SelectItem::Aggregate { name, arg } => {
                    let ty = match aggregate_type(name, arg.as_ref(), table) {
                        Some(t) => t,
                        None => CqlType::Bigint,
                    };
                    let label = match arg {
                        Some(Expr::Column(c)) => format!("{}({c})", name.to_ascii_lowercase()),
                        _ => format!("{}(*)", name.to_ascii_lowercase()),
                    };
                    out.push(ColumnSpec::new(keyspace, &table.name, &label, ty));
                }
            }
        }
        out
    }

    fn page(&self, mut set: RowSet, limit: Option<usize>, opts: &SelectOptions) -> Result<RowSet> {
        let offset = match &opts.paging_state {
            Some(state) => decode_paging_state(state)?,
            None => 0,
        };
        if offset > set.rows.len() {
            return Err(CassandraError::Invalid(
                "Invalid paging state".into(),
            ));
        }
        set.rows.drain(..offset);
        let page_size = match opts.page_size_bytes {
            // Byte budget: count whole encoded rows (length prefix plus cells)
            // and stop before the budget would be exceeded, but never return an
            // empty page while rows remain.
            Some(budget) => {
                let mut used = 0usize;
                let mut count = 0usize;
                for row in &set.rows {
                    let row_bytes: usize = row
                        .iter()
                        .map(|cell| 4 + cell.as_ref().map_or(0, Vec::len))
                        .sum();
                    if count > 0 && used + row_bytes > budget {
                        break;
                    }
                    used += row_bytes;
                    count += 1;
                }
                count
            }
            None => opts.page_size.unwrap_or(usize::MAX),
        };
        let effective = limit.unwrap_or(usize::MAX).min(page_size);
        if set.rows.len() > effective {
            let next = offset + effective;
            set.rows.truncate(effective);
            set.paging_state = Some(next.to_be_bytes().to_vec());
        }
        Ok(set)
    }

    // -- aggregates --------------------------------------------------------

    fn aggregate(
        &self,
        table: &Table,
        s: &SelectStatement,
        keys: &KeyRestrictions,
        rows: Vec<Row>,
        opts: &SelectOptions,
    ) -> Result<ExecResult> {
        let filtered: Vec<Row> = rows
            .into_iter()
            .filter(|row| self.row_matches(table, row, keys).unwrap_or(false))
            .collect();

        let specs = self.output_columns(table, &s.items, keyspace_of(&self.keyspace, table));
        let mut set = RowSet::empty(specs);
        let groups: Vec<Vec<Row>> = if s.group_by.is_empty() {
            vec![filtered]
        } else {
            let mut map: BTreeMap<Vec<String>, Vec<Row>> = BTreeMap::new();
            for row in filtered {
                let key: Vec<String> = s
                    .group_by
                    .iter()
                    .map(|c| {
                        row.values
                            .get(c)
                            .map(|v| v.to_cql_literal())
                            .unwrap_or_else(|| "null".into())
                    })
                    .collect();
                map.entry(key).or_default().push(row);
            }
            map.into_values().collect()
        };
        for group in groups {
            let mut values = Vec::with_capacity(s.items.len());
            for item in &s.items {
                let value = match item {
                    SelectItem::Aggregate { name, arg } => {
                        aggregate_value(name, arg.as_ref(), &group)?
                    }
                    _ => return Err(CassandraError::Invalid(
                        "Cannot mix aggregate and non-aggregate selections".into(),
                    )),
                };
                let ty = aggregate_type(
                    match item {
                        SelectItem::Aggregate { name, .. } => name,
                        _ => "",
                    },
                    arg_of(item),
                    table,
                )
                .unwrap_or(CqlType::Bigint);
                values.push(value.map(|v| encode_value(&ty, &v)).transpose()?);
            }
            set.push_row(values);
        }
        if set.rows.is_empty() && s.group_by.is_empty() {
            // Aggregates over an empty input still produce one row.
            let mut values = Vec::with_capacity(s.items.len());
            for item in &s.items {
                let is_count = matches!(item, SelectItem::Aggregate { name, .. } if name.eq_ignore_ascii_case("count"));
                values.push(if is_count {
                    Some(0i64.to_be_bytes().to_vec())
                } else {
                    None
                });
            }
            set.push_row(values);
        }
        self.page(set, None, opts).map(ExecResult::Rows)
    }
}

fn keyspace_of<'a>(session: &'a str, table: &'a Table) -> &'a str {
    if table.keyspace.is_empty() {
        session
    } else {
        &table.keyspace
    }
}

/// `ORDER BY` may only follow the clustering order or reverse it.
fn reverse_ordering(table: &Table, order_by: &[(String, bool)]) -> bool {
    let mut reverse = false;
    for (name, ascending) in order_by {
        let natural_asc = table.clustering_order(name) == ClusteringOrder::Asc;
        if *ascending != natural_asc {
            reverse = true;
        }
    }
    reverse
}

/// Result type of an aggregate, per Cassandra's rules.
fn aggregate_type(name: &str, arg: Option<&Expr>, table: &Table) -> Option<CqlType> {
    let lower = name.to_ascii_lowercase();
    let column_type = arg.and_then(|e| match e {
        Expr::Column(c) => table.column_type(c).cloned(),
        _ => None,
    });
    match lower.as_str() {
        "count" => Some(CqlType::Bigint),
        "sum" => match column_type {
            Some(CqlType::Int) => Some(CqlType::Bigint),
            Some(CqlType::Smallint) => Some(CqlType::Bigint),
            Some(CqlType::Tinyint) => Some(CqlType::Bigint),
            Some(CqlType::Float) => Some(CqlType::Double),
            Some(t) => Some(t),
            None => Some(CqlType::Bigint),
        },
        "avg" => match column_type {
            Some(CqlType::Int) => Some(CqlType::Int),
            Some(CqlType::Smallint) => Some(CqlType::Smallint),
            Some(CqlType::Tinyint) => Some(CqlType::Tinyint),
            Some(CqlType::Bigint) => Some(CqlType::Bigint),
            Some(CqlType::Float) => Some(CqlType::Float),
            Some(t) => Some(t),
            None => Some(CqlType::Bigint),
        },
        "min" | "max" => column_type.or(Some(CqlType::Text)),
        _ => None,
    }
}

fn aggregate_value(name: &str, arg: Option<&Expr>, rows: &[Row]) -> Result<Option<CqlValue>> {
    let lower = name.to_ascii_lowercase();
    let column = match arg {
        Some(Expr::Column(c)) => Some(c.clone()),
        Some(_) => {
            return Err(CassandraError::Invalid(
                "aggregate arguments must be a column".into(),
            ))
        }
        None => None,
    };
    let values: Vec<&CqlValue> = match &column {
        Some(c) => rows.iter().filter_map(|r| r.values.get(c)).collect(),
        None => Vec::new(),
    };
    match lower.as_str() {
        "count" => Ok(Some(CqlValue::Bigint(values.len() as i64))),
        _ if values.is_empty() => Ok(None),
        "sum" => {
            let mut sum = values[0].clone();
            for v in &values[1..] {
                sum = numeric_add(&sum, v)?;
            }
            Ok(Some(sum))
        }
        "min" => Ok(values
            .iter()
            .min_by(|a, b| a.cmp_total(b))
            .map(|v| (*v).clone())),
        "max" => Ok(values
            .iter()
            .max_by(|a, b| a.cmp_total(b))
            .map(|v| (*v).clone())),
        "avg" => {
            let sum = values[1..]
                .iter()
                .try_fold(values[0].clone(), |acc, v| numeric_add(&acc, v))?;
            numeric_div(&sum, values.len() as i64)
        }
        other => Err(CassandraError::Invalid(format!(
            "Unknown aggregate function '{other}'"
        ))),
    }
}

fn numeric_add(a: &CqlValue, b: &CqlValue) -> Result<CqlValue> {
    Ok(match (a, b) {
        (CqlValue::Int(x), CqlValue::Int(y)) => CqlValue::Bigint(*x as i64 + *y as i64),
        (CqlValue::Bigint(x), CqlValue::Bigint(y)) => CqlValue::Bigint(x + y),
        (CqlValue::Bigint(x), CqlValue::Int(y)) => CqlValue::Bigint(x + *y as i64),
        (CqlValue::Double(x), CqlValue::Double(y)) => CqlValue::Double(x + y),
        (CqlValue::Float(x), CqlValue::Float(y)) => CqlValue::Double(*x as f64 + *y as f64),
        (CqlValue::Double(x), CqlValue::Float(y)) => CqlValue::Double(x + *y as f64),
        _ => {
            return Err(CassandraError::Invalid(
                "sum() is not supported for this column type".into(),
            ))
        }
    })
}

fn numeric_div(a: &CqlValue, n: i64) -> Result<Option<CqlValue>> {
    Ok(match a {
        CqlValue::Bigint(v) => Some(CqlValue::Bigint(v / n)),
        CqlValue::Int(v) => Some(CqlValue::Int(*v / n as i32)),
        CqlValue::Smallint(v) => Some(CqlValue::Smallint((*v as i64 / n) as i16)),
        CqlValue::Tinyint(v) => Some(CqlValue::Tinyint((*v as i64 / n) as i8)),
        CqlValue::Double(v) => Some(CqlValue::Double(v / n as f64)),
        CqlValue::Float(v) => Some(CqlValue::Float(*v / n as f32)),
        CqlValue::Decimal(d) => {
            let unscaled = d.unscaled.clone();
            Some(CqlValue::Decimal(spacestorage_types::CqlDecimal {
                scale: d.scale,
                unscaled: divide_bigint(&unscaled, n),
            }))
        }
        _ => None,
    })
}

fn divide_bigint(v: &spacestorage_types::BigInt, n: i64) -> spacestorage_types::BigInt {
    // Decimal averages are rare enough that conversion through i128 is fine for
    // the magnitudes Cassandra usually sees; fall back to i64 saturating.
    let text = v.to_decimal_string();
    match text.parse::<i128>() {
        Ok(v) => spacestorage_types::BigInt::from_i64((v / n as i128) as i64),
        Err(_) => spacestorage_types::BigInt::from_i64(
            text.parse::<f64>().map(|v| v / n as f64).unwrap_or(0.0) as i64,
        ),
    }
}

/// JSON rendering of a `CqlValue`, matching Cassandra's `toJson` conventions.
pub fn value_to_json(value: &CqlValue) -> String {
    match value {
        CqlValue::Ascii(s) | CqlValue::Text(s) => {
            serde_json::Value::String(s.clone()).to_string()
        }
        CqlValue::Bigint(v) => v.to_string(),
        CqlValue::Blob(b) => format!("\"0x{}\"", hex(b)),
        CqlValue::Boolean(b) => b.to_string(),
        CqlValue::Counter(v) => v.to_string(),
        CqlValue::Date(v) => format!(
            "\"{}\"",
            spacestorage_types::format_date_days(*v as i64 - (1i64 << 31))
        ),
        CqlValue::Decimal(d) => d.to_string(),
        CqlValue::Double(v) => v.to_string(),
        CqlValue::Duration(d) => format!("\"{}\"", spacestorage_types::format_duration(*d)),
        CqlValue::Float(v) => v.to_string(),
        CqlValue::Inet(ip) => format!("\"{ip}\""),
        CqlValue::Int(v) => v.to_string(),
        CqlValue::Smallint(v) => v.to_string(),
        CqlValue::Time(v) => format!("\"{}\"", spacestorage_types::format_time_nanos(*v)),
        CqlValue::Timestamp(v) => format!(
            "\"{}\"",
            spacestorage_types::format_timestamp_millis(*v)
        ),
        CqlValue::Timeuuid(v) | CqlValue::Uuid(v) => {
            format!("\"{}\"", spacestorage_types::format_uuid(*v))
        }
        CqlValue::Tinyint(v) => v.to_string(),
        CqlValue::Varint(v) => v.to_decimal_string(),
        CqlValue::List(items) | CqlValue::Set(items) => {
            let inner: Vec<String> = items.iter().map(value_to_json).collect();
            format!("[{}]", inner.join(","))
        }
        CqlValue::Map(entries) => {
            let inner: Vec<String> = entries
                .iter()
                .map(|(k, v)| format!("{}:{}", value_to_json(k), value_to_json(v)))
                .collect();
            format!("{{{}}}", inner.join(","))
        }
        CqlValue::Tuple(items) => {
            let inner: Vec<String> = items
                .iter()
                .map(|v| v.as_ref().map(value_to_json).unwrap_or_else(|| "null".into()))
                .collect();
            format!("[{}]", inner.join(","))
        }
        CqlValue::Udt(fields) => {
            let inner: Vec<String> = fields
                .iter()
                .map(|(k, v)| {
                    format!(
                        "{}:{}",
                        serde_json::Value::String(k.clone()),
                        v.as_ref().map(value_to_json).unwrap_or_else(|| "null".into())
                    )
                })
                .collect();
            format!("{{{}}}", inner.join(","))
        }
    }
}

fn json_from_cell(value: &Option<Vec<u8>>, ty: &CqlType) -> serde_json::Value {
    match value {
        None => serde_json::Value::Null,
        Some(bytes) => match CqlValue::decode(ty, Some(bytes)) {
            Ok(Some(v)) => serde_json::from_str(&value_to_json(&v))
                .unwrap_or(serde_json::Value::String(value_to_json(&v))),
            _ => serde_json::Value::Null,
        },
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn arg_of(item: &SelectItem) -> Option<&Expr> {
    match item {
        SelectItem::Aggregate { arg, .. } => arg.as_ref(),
        _ => None,
    }
}

fn encode_value(ty: &CqlType, value: &CqlValue) -> Result<Vec<u8>> {
    value
        .encode(ty)
        .map_err(|e| CassandraError::Invalid(format!("Cannot encode value: {e}")))
}

fn invalid_literal(ty: &CqlType, literal: &str, e: impl std::fmt::Display) -> CassandraError {
    CassandraError::Invalid(format!(
        "Invalid value {literal} for column of type {}: {e}",
        ty.cql_name()
    ))
}

fn filtering_error() -> CassandraError {
    CassandraError::Invalid(
        "Cannot execute this query as it might involve data filtering and thus may have \
         unpredictable performance. If you want to execute this query despite the performance \
         unpredictability, use ALLOW FILTERING"
            .into(),
    )
}

fn min_opt(a: Option<usize>, b: Option<usize>) -> Option<usize> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn decode_paging_state(state: &[u8]) -> Result<usize> {
    let bytes: [u8; 8] = state
        .try_into()
        .map_err(|_| CassandraError::Invalid("Invalid paging state".into()))?;
    Ok(u64::from_be_bytes(bytes) as usize)
}

// ---------------------------------------------------------------------------
// Key restrictions
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct KeyRestrictions {
    pub eq: BTreeMap<String, CqlValue>,
    pub in_values: BTreeMap<String, Vec<CqlValue>>,
    pub range: Vec<(String, CompareOp, CqlValue)>,
    pub contains: Vec<(String, CompareOp, CqlValue)>,
    pub token: Vec<(CompareOp, i64)>,
}

// ---------------------------------------------------------------------------
// Row materialisation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct Row {
    pub partition: Vec<u8>,
    pub clustering: Vec<u8>,
    pub values: BTreeMap<String, CqlValue>,
    pub ts: BTreeMap<String, i64>,
    pub expires: BTreeMap<String, i64>,
}

/// Turn one merged partition into rows, resolving tombstones, TTL expiry and
/// collection element cells.
pub fn materialize(table: &Table, partition_key: &[u8], part: &Partition, now: i64) -> Vec<Row> {
    let mut groups: BTreeMap<Vec<u8>, BTreeMap<CellKey, Cell>> = BTreeMap::new();
    for (key, cell) in &part.cells {
        groups
            .entry(key.clustering.clone())
            .or_default()
            .insert(key.clone(), cell.clone());
    }
    // A table without clustering columns still has exactly one row per
    // partition; an insert of only primary-key columns creates it through the
    // static cells alone.
    if groups.is_empty() && table.clustering_key.is_empty() && !part.static_cells.is_empty() {
        groups.insert(Vec::new(), BTreeMap::new());
    }

    let mut out = Vec::new();
    for (clustering, cells) in groups {
        let row_tombstone = cells.get(&CellKey {
            clustering: clustering.clone(),
            column: String::new(),
            path: Vec::new(),
        });
        let mut values = BTreeMap::new();
        let mut ts = BTreeMap::new();
        let mut expires = BTreeMap::new();

        for col in &table.columns {
            if let Some(value) = resolve_column(col, &clustering, &cells, part, now, row_tombstone) {
                values.insert(col.name.clone(), value.0);
                ts.insert(col.name.clone(), value.1);
                if let Some(at) = value.2 {
                    expires.insert(col.name.clone(), at);
                }
            }
        }
        // A row with no live data (only a tombstone) does not exist. Rows whose
        // only cells are the clustering key still exist: Cassandra creates them
        // for `INSERT INTO t (pk, ck) VALUES (...)`.
        let row_deleted_at = row_tombstone.map(|cell| cell.ts).unwrap_or(i64::MIN);
        let has_data = table.clustering_key.is_empty()
            || cells.values().any(|cell| {
                cell.ts > row_deleted_at && !cell.is_tombstone() && !cell.is_expired(now)
            });
        if !has_data && !table.clustering_key.is_empty() {
            continue;
        }
        if values.is_empty() {
            continue;
        }
        out.push(Row {
            partition: partition_key.to_vec(),
            clustering,
            values,
            ts,
            expires,
        });
    }
    out
}

/// Resolve one column for a row: static cells first (partition key and static
/// columns), then row cells, then per-element collection cells.
fn resolve_column(
    col: &Column,
    clustering: &[u8],
    cells: &BTreeMap<CellKey, Cell>,
    part: &Partition,
    now: i64,
    row_tombstone: Option<&Cell>,
) -> Option<(CqlValue, i64, Option<i64>)> {
    if col.kind == ColumnKind::PartitionKey || col.kind == ColumnKind::Static {
        if let Some(cell) = part.static_cells.get(&(col.name.clone(), Vec::new())) {
            if !cell.is_tombstone() && !cell.is_expired(now) {
                if let Some(v) = decode_cell(&col.ty, cell) {
                    return Some((v, cell.ts, cell.expires_at));
                }
            }
            return None;
        }
    }
    let key = CellKey {
        clustering: clustering.to_vec(),
        column: col.name.clone(),
        path: Vec::new(),
    };
    let whole = cells.get(&key).filter(|c| !c.is_expired(now));
    if let Some(cell) = whole {
        if cell.is_tombstone() {
            return None;
        }
        if let Some(at) = row_tombstone {
            if at.ts >= cell.ts {
                return None;
            }
        }
    }
    let whole_value = whole.and_then(|c| decode_cell(&col.ty, c).map(|v| (v, c.ts, c.expires_at)));

    // Collection elements override the whole value when newer.
    if matches!(
        col.ty.unfrozen(),
        CqlType::Set(_) | CqlType::Map(_, _)
    ) {
        let mut elements: Vec<(Vec<u8>, &Cell)> = cells
            .iter()
            .filter(|(k, _)| k.clustering == clustering && k.column == col.name && !k.path.is_empty())
            .map(|(k, c)| (k.path.clone(), c))
            .filter(|(_, c)| !c.is_expired(now))
            .collect();
        if !elements.is_empty() {
            elements.sort_by(|a, b| a.0.cmp(&b.0));
            if let Some(resolved) = assemble_collection(&col.ty, &elements, whole_value.as_ref()) {
                return Some(resolved);
            }
        }
    }
    whole_value
}

fn assemble_collection(
    ty: &CqlType,
    elements: &[(Vec<u8>, &Cell)],
    whole: Option<&(CqlValue, i64, Option<i64>)>,
) -> Option<(CqlValue, i64, Option<i64>)> {
    let (elem_ty, is_map) = match ty.unfrozen() {
        CqlType::Set(e) => ((**e).clone(), false),
        CqlType::Map(k, v) => (CqlType::Tuple(vec![(**k).clone(), (**v).clone()]), true),
        _ => return whole.cloned(),
    };
    let base_ts = whole.map(|w| w.1).unwrap_or(i64::MIN);
    let mut items: Vec<(CqlValue, Option<CqlValue>)> = Vec::new();
    let mut max_ts = base_ts;
    for (path, cell) in elements {
        if cell.ts < base_ts {
            continue;
        }
        max_ts = max_ts.max(cell.ts);
        let Some(raw) = keys::decode_path(path) else {
            continue;
        };
        if is_map {
            let CqlType::Tuple(parts) = &elem_ty else {
                continue;
            };
            let Ok(Some(CqlValue::Tuple(mut pair))) = CqlValue::decode(&elem_ty, Some(raw)) else {
                continue;
            };
            if pair.len() != 2 {
                continue;
            }
            let _ = parts;
            let key = pair[0].take()?;
            let value = pair[1].take();
            items.retain(|(k, _)| k.cmp_total(&key) != Ordering::Equal);
            if !cell.is_tombstone() {
                if let Some(v) = value {
                    items.push((key, Some(v)));
                }
            }
        } else {
            let Ok(Some(key)) = CqlValue::decode(&elem_ty, Some(raw)) else {
                continue;
            };
            items.retain(|(k, _)| k.cmp_total(&key) != Ordering::Equal);
            if !cell.is_tombstone() {
                items.push((key, None));
            }
        }
    }
    items.sort_by(|a, b| a.0.cmp_total(&b.0));
    let value = if is_map {
        CqlValue::Map(
            items
                .into_iter()
                .filter_map(|(k, v)| v.map(|v| (k, v)))
                .collect(),
        )
    } else {
        CqlValue::Set(items.into_iter().map(|(k, _)| k).collect())
    };
    Some((value, max_ts, None))
}

fn decode_cell(ty: &CqlType, cell: &Cell) -> Option<CqlValue> {
    let bytes = cell.value.as_ref()?;
    CqlValue::decode(ty, Some(bytes)).ok().flatten()
}

// ---------------------------------------------------------------------------
// LIMIT / LIKE helpers
// ---------------------------------------------------------------------------

fn like(text: &str, pattern: &str) -> bool {
    let t: Vec<char> = text.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    // Iterative glob with `%` (any run) and `_` (one char).
    let (mut ti, mut pi) = (0usize, 0usize);
    let (mut star, mut mark) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '_' || p[pi] == t[ti]) {
            ti += 1;
            pi += 1;
        } else if pi < p.len() && p[pi] == '%' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '%' {
        pi += 1;
    }
    pi == p.len()
}

fn date_days(ms: i64) -> u32 {
    let days = ms.div_euclid(86_400_000) as i64;
    (days + (1i64 << 31)) as u32
}

fn uuid_v4() -> u128 {
    let bytes = *uuid::Uuid::new_v4().as_bytes();
    u128::from_be_bytes(bytes)
}

/// Build a version-1 time UUID from a millisecond timestamp.
///
/// UUID v1 packs the 60-bit 100-ns timestamp as `time_low(32) | time_mid(16) |
/// time_hi(12)`, which is what `UUIDGen.getTimeUUID` produces in Cassandra.
fn timeuuid_for(ms: u64) -> u128 {
    const UUID_EPOCH_OFFSET: u64 = 0x01B21D_D21381_4000;
    let ts = ms.saturating_mul(10_000).saturating_add(UUID_EPOCH_OFFSET);
    let time_low = (ts & 0xFFFF_FFFF) as u128;
    let time_mid = ((ts >> 32) & 0xFFFF) as u128;
    let time_hi = ((ts >> 48) & 0x0FFF) as u128;
    let msb = (time_low << 32) | (time_mid << 16) | 0x1000 | time_hi;
    let random = uuid::Uuid::new_v4().as_bytes().to_vec();
    let clock_seq = (((random[6] as u128) << 8) | random[7] as u128) & 0x3FFF;
    let mut node: u128 = 0;
    for b in &random[8..14] {
        node = (node << 8) | *b as u128;
    }
    (msb << 64) | ((clock_seq | 0x8000) << 48) | node
}

fn timeuuid_millis(v: u128) -> u64 {
    const UUID_EPOCH_OFFSET: u64 = 0x01B21D_D21381_4000;
    let msb = (v >> 64) as u64;
    let time_low = (msb >> 32) & 0xFFFF_FFFF;
    let time_mid = (msb >> 16) & 0xFFFF;
    let time_hi = msb & 0x0FFF;
    let ts = (time_hi << 48) | (time_mid << 32) | time_low;
    (ts.saturating_sub(UUID_EPOCH_OFFSET)) / 10_000
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn like_matches_cassandra_wildcards() {
        assert!(like("hello", "h%"));
        assert!(like("hello", "%llo"));
        assert!(like("hello", "h_llo"));
        assert!(like("hello", "%ell%"));
        assert!(!like("hello", "h_lo"));
        assert!(like("hello", "%"));
    }

    #[test]
    fn timeuuid_roundtrips_millis() {
        let ms = 1_700_000_000_123u64;
        assert_eq!(timeuuid_millis(timeuuid_for(ms)), ms);
    }
}

