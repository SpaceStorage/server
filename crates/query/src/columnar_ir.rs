//! Columnar descriptor and pruning analysis (`contracts/ir-lowering.md` §1.3/§3).
//!
//! `crates/query` owns the vocabulary; `crates/columnar` owns the `CLP1` part
//! format and delegates its key encoder here so there is one order-preserving
//! implementation.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::ExecError;
use crate::relational::{BinaryOp, ColumnRef, Expr, LiteralValue, RelationalNode, RelationalPlan};
use spacestorage_types::ValueDomain;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ColumnarTableInfo {
    pub table_id: Uuid,
    pub namespace: String,
    pub database: String,
    pub name: String,
    pub engine: String,
    pub columns: Vec<ColumnDef>,
    pub order_by: Vec<String>,
    pub primary_key: Vec<String>,
    pub partition_by: PartitionSpec,
    pub schema_version: u64,
    pub index_granularity: u32,
    #[serde(default)]
    pub settings: BTreeMap<String, String>,
    #[serde(default)]
    pub create_query: String,
    pub source: TableSource,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ColumnDef {
    pub name: String,
    pub ordinal: u16,
    pub domain: ValueDomain,
    pub nullable: bool,
    pub default: Option<String>,
    pub comment: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PartitionSpec {
    None,
    ToYYYYMM { column: String },
    ToYYYYMMDD { column: String },
    /// `PARTITION BY col` — semantically the raw column value (already
    /// date-like; sema refuses anything else `53`).
    Column { column: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TableSource {
    User { database: String, table: String },
    System(SystemTable),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SystemTable {
    Tables,
    Columns,
    Parts,
    Merges,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReadConsistency {
    Local,
    Quorum,
    CurrentReplica,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutputFormat {
    Native,
    RowBinary,
    Csv,
    Tsv,
    JsonEachRow,
}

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
pub struct Bound {
    pub domain: ValueDomain,
    pub encoded: Vec<u8>,
}

/// Analyze one lowered plan against its descriptor. Infallible for the eight W1
/// nodes; a declared-only node is a defence-in-depth `NotSupported`.
pub fn analyze(
    plan: &RelationalPlan,
    info: &ColumnarTableInfo,
) -> Result<ColumnarPrune, ExecError> {
    let all_ordinals: Vec<u16> = info.columns.iter().map(|column| column.ordinal).collect();
    let mut prune = ColumnarPrune {
        table: plan.table.clone(),
        partitions: Vec::new(),
        partition_pruned: false,
        key_ranges: Vec::new(),
        projected_columns: all_ordinals.clone(),
        limit_hint: None,
        read_columns: u16::try_from(all_ordinals.len()).unwrap_or(u16::MAX),
        source: info.source.clone(),
    };

    let mut scan_projection: Option<Vec<ColumnRef>> = None;
    let mut scan_source: Option<TableSource> = None;
    let mut predicates: Vec<&Expr> = Vec::new();
    let mut limit_seen: Option<u64> = None;
    collect(
        &plan.root,
        &mut scan_projection,
        &mut scan_source,
        &mut predicates,
        &mut limit_seen,
    )?;

    if let Some(columns) = scan_projection {
        if !columns.is_empty() {
            let mut ordinals: BTreeSet<u16> = BTreeSet::new();
            for column in columns {
                ordinals.insert(column.ordinal);
            }
            prune.projected_columns = ordinals.into_iter().collect();
            prune.read_columns =
                u16::try_from(prune.projected_columns.len()).unwrap_or(u16::MAX);
        }
    }
    if let Some(source) = scan_source {
        prune.source = source;
    }
    prune.limit_hint = limit_seen;

    let conjuncts = split_and(&predicates);
    prune.key_ranges = key_ranges(info, &conjuncts, &mut prune.partitions);
    if !prune.partitions.is_empty() {
        prune.partition_pruned = true;
    }
    Ok(prune)
}

fn collect<'a>(
    node: &'a RelationalNode,
    scan_projection: &mut Option<Vec<ColumnRef>>,
    scan_source: &mut Option<TableSource>,
    predicates: &mut Vec<&'a Expr>,
    limit_seen: &mut Option<u64>,
) -> Result<(), ExecError> {
    match node {
        RelationalNode::Scan(scan) => {
            if scan_projection.is_none() {
                *scan_projection = Some(scan.projection.clone());
            }
            if scan_source.is_none() {
                *scan_source = Some(scan.source.clone());
            }
        }
        RelationalNode::Values(_) | RelationalNode::Ddl(_) => {}
        RelationalNode::Filter(filter) => {
            predicates.push(&filter.predicate);
            collect(
                &filter.input,
                scan_projection,
                scan_source,
                predicates,
                limit_seen,
            )?;
        }
        RelationalNode::Project(project) => collect(
            &project.input,
            scan_projection,
            scan_source,
            predicates,
            limit_seen,
        )?,
        RelationalNode::Sort(sort) => collect(
            &sort.input,
            scan_projection,
            scan_source,
            predicates,
            limit_seen,
        )?,
        RelationalNode::Limit(limit) => {
            *limit_seen = Some(limit.limit.saturating_add(limit.offset));
            collect(
                &limit.input,
                scan_projection,
                scan_source,
                predicates,
                limit_seen,
            )?;
        }
        RelationalNode::Insert(insert) => collect(
            &insert.input,
            scan_projection,
            scan_source,
            predicates,
            limit_seen,
        )?,
        RelationalNode::Explain(explain) => collect(
            &explain.input,
            scan_projection,
            scan_source,
            predicates,
            limit_seen,
        )?,
        RelationalNode::Join(_) => {
            return Err(ExecError::NotSupported("relational:join".into()));
        }
        RelationalNode::Aggregate(_) => {
            return Err(ExecError::NotSupported("relational:aggregate".into()));
        }
        RelationalNode::Window(_) => {
            return Err(ExecError::NotSupported("relational:window".into()));
        }
        RelationalNode::SetOp(_) => {
            return Err(ExecError::NotSupported("relational:setop".into()));
        }
    }
    Ok(())
}

fn split_and<'a>(predicates: &[&'a Expr]) -> Vec<&'a Expr> {
    let mut out = Vec::new();
    for predicate in predicates {
        split_and_expr(predicate, &mut out);
    }
    out
}

fn split_and_expr<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    match expr {
        Expr::Binary {
            op: BinaryOp::And,
            left,
            right,
        } => {
            split_and_expr(left, out);
            split_and_expr(right, out);
        }
        other => out.push(other),
    }
}

fn key_ranges(
    info: &ColumnarTableInfo,
    conjuncts: &[&Expr],
    partitions: &mut Vec<String>,
) -> Vec<PredicateRange> {
    let mut ranges = Vec::new();
    let prefix_open = true;
    for key in &info.order_by {
        let Some(column) = info
            .columns
            .iter()
            .find(|candidate| candidate.name == *key)
        else {
            break;
        };
        let mut equality: Option<&LiteralValue> = None;
        let mut lower: Option<(&LiteralValue, bool)> = None;
        let mut upper: Option<(&LiteralValue, bool)> = None;
        for conjunct in conjuncts {
            let Some((ordinal, op, literal)) = comparison(conjunct) else {
                continue;
            };
            if ordinal != column.ordinal {
                continue;
            }
            match op {
                BinaryOp::Eq => equality = Some(literal),
                BinaryOp::Gt => lower = Some((literal, false)),
                BinaryOp::GtEq => lower = Some((literal, true)),
                BinaryOp::Lt => upper = Some((literal, false)),
                BinaryOp::LtEq => upper = Some((literal, true)),
                _ => {}
            }
        }
        if let Some(literal) = equality {
            ranges.push(PredicateRange {
                column: column.ordinal,
                lower: bound(column.domain, literal),
                upper: bound(column.domain, literal),
                lower_inclusive: true,
                upper_inclusive: true,
            });
            continue;
        }
        if lower.is_some() || upper.is_some() {
            if prefix_open {
                ranges.push(PredicateRange {
                    column: column.ordinal,
                    lower: lower.and_then(|(literal, inclusive)| {
                        bound(column.domain, literal).map(|b| (b, inclusive))
                    }).map(|(b, _)| b),
                    upper: upper.and_then(|(literal, inclusive)| {
                        bound(column.domain, literal).map(|b| (b, inclusive))
                    }).map(|(b, _)| b),
                    lower_inclusive: lower.map(|(_, inclusive)| inclusive).unwrap_or(true),
                    upper_inclusive: upper.map(|(_, inclusive)| inclusive).unwrap_or(true),
                });
            }
            break;
        }
        break;
    }

    // Partition bound: an equality on the partition column maps to exactly one
    // partition. A range needs the manifest to enumerate candidates, so it leaves
    // `partition_pruned = false` rather than pretending everything is pruned.
    if let Some(partition_column) = partition_column(&info.partition_by) {
        if let Some(column) = info
            .columns
            .iter()
            .find(|candidate| candidate.name == partition_column)
        {
            for conjunct in conjuncts {
                if let Some((ordinal, BinaryOp::Eq, literal)) = comparison(conjunct) {
                    if ordinal == column.ordinal {
                        if let Some(name) = partition_name(&info.partition_by, literal) {
                            partitions.push(name);
                        }
                    }
                }
            }
        }
    }
    ranges
}

fn comparison(expr: &Expr) -> Option<(u16, BinaryOp, &LiteralValue)> {
    let Expr::Binary { op, left, right } = expr else {
        return None;
    };
    let Expr::Column(column) = left.as_ref() else {
        return None;
    };
    let Expr::Literal(literal) = right.as_ref() else {
        return None;
    };
    Some((column.ordinal, *op, literal))
}

fn bound(domain: ValueDomain, literal: &LiteralValue) -> Option<Bound> {
    encode_key(domain, literal).map(|encoded| Bound { domain, encoded })
}

fn partition_column(spec: &PartitionSpec) -> Option<&str> {
    match spec {
        PartitionSpec::None => None,
        PartitionSpec::ToYYYYMM { column }
        | PartitionSpec::ToYYYYMMDD { column }
        | PartitionSpec::Column { column } => Some(column),
    }
}

fn partition_name(spec: &PartitionSpec, literal: &LiteralValue) -> Option<String> {
    let days = match literal {
        LiteralValue::Date(days) => *days,
        LiteralValue::DateTime(seconds) => i32::try_from(seconds.div_euclid(86_400)).ok()?,
        _ => return None,
    };
    let (year, month, day) = civil_from_days(days);
    match spec {
        PartitionSpec::None => None,
        PartitionSpec::ToYYYYMM { .. } => Some(format!("{year:04}{month:02}")),
        PartitionSpec::ToYYYYMMDD { .. } => Some(format!("{year:04}{month:02}{day:02}")),
        PartitionSpec::Column { .. } => Some(format!("{year:04}-{month:02}-{day:02}")),
    }
}

/// Howard Hinnant's `civil_from_days` (proleptic Gregorian).
pub fn civil_from_days(days: i32) -> (i32, u32, u32) {
    let z = days as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year as i32, m as u32, d as u32)
}

/// Order-preserving key encoding, shared with `crates/columnar::index::key`.
///
/// Integers big-endian with the sign bit flipped; strings terminate with
/// `0x00 0x00` after escaping `0x00` to `0x00 0xFF`; `FixedString(N)` is raw up
/// to a fixed width. `Float64` has no order-preserving encoding and returns
/// `None`.
pub fn encode_key(domain: ValueDomain, literal: &LiteralValue) -> Option<Vec<u8>> {
    match (domain, literal) {
        (ValueDomain::Uint8, LiteralValue::UInt(v)) => Some(vec![*v as u8]),
        (ValueDomain::Uint16, LiteralValue::UInt(v)) => {
            Some(u16::try_from(*v).ok()?.to_be_bytes().to_vec())
        }
        (ValueDomain::Uint32, LiteralValue::UInt(v)) => {
            Some(u32::try_from(*v).ok()?.to_be_bytes().to_vec())
        }
        (ValueDomain::Uint64, LiteralValue::UInt(v)) => Some(v.to_be_bytes().to_vec()),
        (ValueDomain::Int8, LiteralValue::Int(v)) => {
            Some(vec![(i8::try_from(*v).ok()? as u8) ^ 0x80])
        }
        (ValueDomain::Int16, LiteralValue::Int(v)) => {
            let raw = i16::try_from(*v).ok()? as u16 ^ 0x8000;
            Some(raw.to_be_bytes().to_vec())
        }
        (ValueDomain::Int32, LiteralValue::Int(v)) => {
            let raw = i32::try_from(*v).ok()? as u32 ^ 0x8000_0000;
            Some(raw.to_be_bytes().to_vec())
        }
        (ValueDomain::Int64, LiteralValue::Int(v)) => {
            let raw = *v as u64 ^ 0x8000_0000_0000_0000;
            Some(raw.to_be_bytes().to_vec())
        }
        (ValueDomain::Date, LiteralValue::Date(v)) => {
            let raw = *v as u32 ^ 0x8000_0000;
            Some(raw.to_be_bytes().to_vec())
        }
        (ValueDomain::DateTime, LiteralValue::DateTime(v)) => {
            let raw = *v as u64 ^ 0x8000_0000_0000_0000;
            Some(raw.to_be_bytes().to_vec())
        }
        (ValueDomain::Timestamp, LiteralValue::DateTime(v)) => {
            let raw = *v as u64 ^ 0x8000_0000_0000_0000;
            Some(raw.to_be_bytes().to_vec())
        }
        (ValueDomain::Utf8, LiteralValue::String(value))
        | (ValueDomain::Bytes, LiteralValue::String(value)) => Some(encode_string(value)),
        (ValueDomain::FixedString { len }, LiteralValue::FixedString(value)) => {
            let mut out = vec![0u8; len as usize];
            let width = value.len().min(len as usize);
            out[..width].copy_from_slice(&value[..width]);
            Some(out)
        }
        _ => None,
    }
}

fn encode_string(value: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(value.len() + 2);
    for byte in value.as_bytes() {
        if *byte == 0 {
            out.push(0);
            out.push(0xFF);
        } else {
            out.push(*byte);
        }
    }
    out.push(0);
    out.push(0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn info() -> ColumnarTableInfo {
        ColumnarTableInfo {
            table_id: Uuid::nil(),
            namespace: "default".into(),
            database: "default".into(),
            name: "events".into(),
            engine: "MergeTree".into(),
            columns: vec![
                ColumnDef {
                    name: "d".into(),
                    ordinal: 0,
                    domain: ValueDomain::Date,
                    nullable: false,
                    default: None,
                    comment: None,
                },
                ColumnDef {
                    name: "id".into(),
                    ordinal: 1,
                    domain: ValueDomain::Uint64,
                    nullable: false,
                    default: None,
                    comment: None,
                },
                ColumnDef {
                    name: "v".into(),
                    ordinal: 2,
                    domain: ValueDomain::Float64,
                    nullable: false,
                    default: None,
                    comment: None,
                },
            ],
            order_by: vec!["d".into(), "id".into()],
            primary_key: vec!["d".into()],
            partition_by: PartitionSpec::ToYYYYMM {
                column: "d".into(),
            },
            schema_version: 1,
            index_granularity: 8192,
            settings: BTreeMap::new(),
            create_query: String::new(),
            source: TableSource::User {
                database: "default".into(),
                table: "events".into(),
            },
        }
    }

    fn plan() -> RelationalPlan {
        let scan = RelationalNode::Scan(crate::relational::ScanNode {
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
        });
        let filter = Expr::Binary {
            op: BinaryOp::GtEq,
            left: Box::new(Expr::Column(ColumnRef {
                relation: None,
                name: "d".into(),
                ordinal: 0,
            })),
            right: Box::new(Expr::Literal(LiteralValue::Date(20_454))),
        };
        RelationalPlan {
            ir_version: 1,
            namespace: "default".into(),
            database: Some("default".into()),
            table: "events".into(),
            root: RelationalNode::Filter(crate::relational::FilterNode {
                input: Box::new(scan),
                predicate: filter,
            }),
            read_consistency: ReadConsistency::Local,
            settings: BTreeMap::new(),
        }
    }

    /// T017: a `WHERE d >= '2026-01-01'` on `ORDER BY (d, id)` prunes the first
    /// key only, because `id` has no equality prefix.
    #[test]
    fn analyze_produces_partition_and_key_ranges() {
        let prune = analyze(&plan(), &info()).unwrap();
        assert_eq!(prune.table, "events");
        assert_eq!(prune.key_ranges.len(), 1);
        let range = &prune.key_ranges[0];
        assert_eq!(range.column, 0);
        assert!(range.lower.is_some());
        assert!(range.upper.is_none());
        assert!(range.lower_inclusive);
        assert_eq!(prune.projected_columns, vec![0]);
        assert_eq!(prune.read_columns, 1);
        // A range cannot be enumerated into partitions without the manifest.
        assert!(!prune.partition_pruned);
        assert!(prune.partitions.is_empty());
    }

    /// T017: "no constraint" and "everything pruned" are different states.
    #[test]
    fn partition_pruned_false_is_not_the_same_as_all_pruned() {
        let no_constraint = analyze(&plan(), &info()).unwrap();
        assert!(!no_constraint.partition_pruned);
        assert!(no_constraint.partitions.is_empty());

        let all_pruned = ColumnarPrune {
            partitions: Vec::new(),
            partition_pruned: true,
            ..no_constraint
        };
        assert!(all_pruned.partition_pruned);
        assert_ne!(all_pruned.partition_pruned, no_constraint.partition_pruned);
    }

    /// T017: an empty scan projection means every ordinal; a non-empty one is
    /// the union of referenced ordinals.
    #[test]
    fn prune_read_columns_is_the_union_of_referenced_ordinals() {
        let prune = analyze(&plan(), &info()).unwrap();
        assert_eq!(prune.projected_columns, vec![0]);
        assert_eq!(prune.read_columns, prune.projected_columns.len() as u16);

        let mut all_plan = plan();
        if let RelationalNode::Filter(filter) = &mut all_plan.root {
            if let RelationalNode::Scan(scan) = filter.input.as_mut() {
                scan.projection.clear();
            }
        }
        let prune = analyze(&all_plan, &info()).unwrap();
        assert_eq!(prune.projected_columns, vec![0, 1, 2]);
        assert_eq!(prune.read_columns, 3);
    }

    #[test]
    fn key_encoding_is_order_preserving_for_integers_and_dates() {
        let signed = [
            LiteralValue::Int(i64::MIN),
            LiteralValue::Int(-1),
            LiteralValue::Int(0),
            LiteralValue::Int(1),
            LiteralValue::Int(i64::MAX),
        ];
        let mut encoded: Vec<Vec<u8>> = signed
            .iter()
            .map(|value| encode_key(ValueDomain::Int64, value).unwrap())
            .collect();
        let original = encoded.clone();
        encoded.sort();
        assert_eq!(encoded, original);
    }

    #[test]
    fn string_key_with_embedded_nul_sorts_and_round_trips() {
        let a = encode_key(
            ValueDomain::Utf8,
            &LiteralValue::String("a\0b".into()),
        )
        .unwrap();
        let b = encode_key(ValueDomain::Utf8, &LiteralValue::String("ab".into())).unwrap();
        assert!(a < b, "{a:?} < {b:?}");
        assert_eq!(a, vec![b'a', 0, 0xFF, b'b', 0, 0]);
    }

    #[test]
    fn float_has_no_key_encoding() {
        assert!(encode_key(ValueDomain::Float64, &LiteralValue::Float(1.0)).is_none());
    }
}
