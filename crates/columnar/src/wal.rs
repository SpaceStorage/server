//! `CCP1` columnar WAL payload (`contracts/manifest-and-recovery.md` §5).
//!
//! One `CCP1` envelope is the payload of one `013` `WalRecord` of type
//! `WalRecordType::Put`. The durable WAL owns framing, segment rotation, group
//! commit and `fdatasync`; this module owns only the columnar bytes. Every
//! record carries `table_id`, a UUIDv7 `command_id`, `lsn` and a kind
//! discriminator, so replay can filter by table and deduplicate by `block_seq`
//! without decoding another table's columns.
//!
//! An insert block's column payload is exactly [`crate::plain::encode_column`],
//! the same codec a part block uses, so recovery and part writing cannot
//! diverge.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use spacestorage_query::columnar_ir::ColumnarTableInfo;
use spacestorage_storage::WalRecordType;
use uuid::Uuid;

use crate::error::{ColumnarError, QuarantineReason};
use crate::plain::{
    domain_from_tag, domain_tag, fixed_width, BlockColumn,
};

/// Payload magic.
pub const CCP1_MAGIC: [u8; 4] = *b"CCP1";
/// The only version W1 writes and reads.
pub const CCP1_VERSION: u16 = 1;

pub const KIND_INSERT_BLOCK: u8 = 1;
pub const KIND_CREATE_TABLE: u8 = 2;
pub const KIND_DROP_TABLE: u8 = 3;
pub const KIND_MERGE_COMMIT: u8 = 4;
/// `ALTER TABLE … UPDATE|DELETE` (`T155`, `FR-CH-080/081`): the durable command.
pub const KIND_MUTATION_COMMAND: u8 = 5;
/// One finished input part of a mutation (`T155`): the part-level completion
/// record that makes a restart resume instead of redo.
pub const KIND_MUTATION_PART: u8 = 6;
/// `RENAME TABLE` (`T158a`, `FR-CH-016/249`): one durable record for the whole
/// rename set, so a crash cannot leave half a rename committed.
pub const KIND_RENAME_TABLES: u8 = 7;
/// One partition operation (`T158a`/`T158f`, `FR-CH-085/249`): the committed
/// part set for `MOVE`/`DETACH`/`ATTACH`/`REPLACE`/`FETCH`.
pub const KIND_PARTITION_OP: u8 = 8;
/// One durable schema change (`T171`, `FR-CH-062`): the old and new table
/// descriptors around an `ALTER … MODIFY COLUMN` rewrite.
pub const KIND_ALTER_SCHEMA: u8 = 9;
/// One atomic source insert and its `MATERIALIZED VIEW` derived writes
/// (`T193`, `FR-CH-156/158`): the source block and every target block are one
/// durable unit, so a trigger failure can never leave a source row whose
/// derived row is missing.
pub const KIND_INSERT_TRANSACTION: u8 = 10;

/// One decoded columnar WAL record.
#[derive(Debug, Clone, PartialEq)]
pub struct Ccp1Record {
    pub table_id: Uuid,
    pub command_id: Uuid,
    pub lsn: u64,
    pub body: Ccp1Body,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Ccp1Body {
    InsertBlock(InsertBlock),
    CreateTable(CreateTable),
    DropTable(DropTable),
    MergeCommit(MergeCommit),
    MutationCommand(MutationCommand),
    MutationPart(MutationPart),
    RenameTables(RenameTables),
    PartitionOp(PartitionOp),
    AlterSchema(AlterSchema),
    InsertTransaction(InsertTransaction),
}

impl Ccp1Record {
    pub fn kind(&self) -> u8 {
        match self.body {
            Ccp1Body::InsertBlock(_) => KIND_INSERT_BLOCK,
            Ccp1Body::CreateTable(_) => KIND_CREATE_TABLE,
            Ccp1Body::DropTable(_) => KIND_DROP_TABLE,
            Ccp1Body::MergeCommit(_) => KIND_MERGE_COMMIT,
            Ccp1Body::MutationCommand(_) => KIND_MUTATION_COMMAND,
            Ccp1Body::MutationPart(_) => KIND_MUTATION_PART,
            Ccp1Body::RenameTables(_) => KIND_RENAME_TABLES,
            Ccp1Body::PartitionOp(_) => KIND_PARTITION_OP,
            Ccp1Body::AlterSchema(_) => KIND_ALTER_SCHEMA,
            Ccp1Body::InsertTransaction(_) => KIND_INSERT_TRANSACTION,
        }
    }

    /// The `013` record type every `CCP1` payload uses.
    pub fn record_type(&self) -> WalRecordType {
        WalRecordType::Put
    }

    pub fn block_seq(&self) -> Option<u64> {
        match &self.body {
            Ccp1Body::InsertBlock(block) => Some(block.block_seq),
            _ => None,
        }
    }

    pub fn insert_block(&self) -> Option<&InsertBlock> {
        match &self.body {
            Ccp1Body::InsertBlock(block) => Some(block),
            _ => None,
        }
    }

    pub fn merge_commit(&self) -> Option<&MergeCommit> {
        match &self.body {
            Ccp1Body::MergeCommit(commit) => Some(commit),
            _ => None,
        }
    }

    pub fn mutation_command(&self) -> Option<&MutationCommand> {
        match &self.body {
            Ccp1Body::MutationCommand(command) => Some(command),
            _ => None,
        }
    }

    pub fn mutation_part(&self) -> Option<&MutationPart> {
        match &self.body {
            Ccp1Body::MutationPart(part) => Some(part),
            _ => None,
        }
    }

    pub fn rename_tables(&self) -> Option<&RenameTables> {
        match &self.body {
            Ccp1Body::RenameTables(rename) => Some(rename),
            _ => None,
        }
    }

    pub fn partition_op(&self) -> Option<&PartitionOp> {
        match &self.body {
            Ccp1Body::PartitionOp(op) => Some(op),
            _ => None,
        }
    }

    pub fn alter_schema(&self) -> Option<&AlterSchema> {
        match &self.body {
            Ccp1Body::AlterSchema(change) => Some(change),
            _ => None,
        }
    }

    /// `T193`: the source block plus every derived target block committed by one
    /// durable record.
    pub fn insert_transaction(&self) -> Option<&InsertTransaction> {
        match &self.body {
            Ccp1Body::InsertTransaction(transaction) => Some(transaction),
            _ => None,
        }
    }

    /// Every table this record writes. Recovery uses it to boot a target whose
    /// only rows arrive through a materialized-view trigger.
    pub fn touched_table_ids(&self) -> Vec<Uuid> {
        let mut out = vec![self.table_id];
        match &self.body {
            Ccp1Body::InsertTransaction(transaction) => {
                out.extend(transaction.derived.iter().map(|derived| derived.table_id));
            }
            Ccp1Body::PartitionOp(op) => {
                if let Some(other) = op.other_table_id {
                    out.push(other);
                }
            }
            _ => {}
        }
        out
    }

    /// The second table a partition op touches (`MOVE`/`REPLACE`/`FETCH`), so
    /// replay can attribute the record to either side.
    pub fn other_table_id(&self) -> Option<Uuid> {
        match &self.body {
            Ccp1Body::PartitionOp(op) => op.other_table_id,
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InsertBlock {
    pub block_seq: u64,
    pub schema_version: u64,
    pub partition_id: String,
    pub row_count: u32,
    /// Encoded columns keyed by ordinal.
    pub columns: BTreeMap<u16, BlockColumn>,
    pub min_ts: Option<i64>,
    pub max_ts: Option<i64>,
}

impl InsertBlock {
    /// The accounted size of this block: plain column bytes plus a fixed header
    /// allowance. The memtable budget uses this exact value before WAL append.
    pub fn accounted_bytes(&self) -> u64 {
        let columns: u64 = self
            .columns
            .values()
            .map(|column| column.plain.len() as u64 + 8)
            .sum();
        columns + self.partition_id.len() as u64 + 64
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreateTable {
    pub schema_version: u64,
    pub descriptor: ColumnarTableInfo,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropTable {
    pub schema_version: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeCommit {
    pub job_id: Uuid,
    pub output_part_name: String,
    pub output_partition: String,
    pub output_level: u8,
    pub output_seq: u64,
    pub output_rows: u64,
    pub output_bytes: u64,
    pub output_footer_crc32: u32,
    pub output_flushed_lsn: u64,
    pub inputs: Vec<String>,
}

/// The durable `ALTER TABLE … UPDATE|DELETE|MATERIALIZE TTL` command (`T155`).
///
/// `mutation_id` is assigned once, before any part is touched, so replay after a
/// crash resumes the same mutation rather than starting a second one. `targets`
/// is the exact input set accepted at that moment: an insert that lands after
/// the command is not silently swept into it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MutationCommand {
    pub mutation_id: Uuid,
    pub schema_version: u64,
    /// The lowered commands, replayed verbatim by recovery.
    pub commands: Vec<spacestorage_query::relational::AlterOp>,
    pub targets: Vec<String>,
    pub create_time_ms: u64,
    /// The rendered command text, for `system.mutations.command`.
    pub command: String,
}

/// One finished input part of a mutation (`T155`).
///
/// `output_part_name == None` means the mutation removed every row of the input,
/// so the input is simply dropped. A committed record whose output is not yet
/// listed is republished by recovery exactly once.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MutationPart {
    pub mutation_id: Uuid,
    pub input_part_name: String,
    pub output_part_name: Option<String>,
    pub output_partition: String,
    pub output_level: u8,
    pub output_seq: u64,
    pub output_rows: u64,
    pub output_bytes: u64,
    pub output_footer_crc32: u32,
    pub output_min_key: Option<Vec<u8>>,
    pub output_max_key: Option<Vec<u8>>,
    pub output_min_ts: Option<i64>,
    pub output_max_ts: Option<i64>,
}

/// One durable `RENAME TABLE` (`T158a`): the whole pair set is one record, so a
/// crash cannot commit half a rename.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenameTables {
    pub pairs: Vec<spacestorage_query::relational::RenameTableOp>,
}

/// The operation a [`PartitionOp`] records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PartitionOpKind {
    /// `MOVE PARTITION … TO TABLE`: remove from `table_id`, add to `other`.
    Move,
    /// `DETACH PARTITION`: remove from the live set.
    Detach,
    /// `DROP PARTITION`: remove from the live set and delete the files.
    Drop,
    /// `ATTACH PARTITION`: add to the live set.
    Attach,
    /// `REPLACE PARTITION … FROM`: `other`'s parts replace `table_id`'s.
    Replace,
    /// `FETCH PARTITION … FROM`: copy `other`'s parts into `table_id`.
    Fetch,
    /// `TRUNCATE TABLE`: remove every live part of `table_id` in one generation.
    /// `partition_id` is empty because the operation spans every partition; the
    /// removed part list carries each part's own partition id for replay.
    Truncate,
}

/// One committed partition operation (`T158a`/`T158f`): the exact part set the
/// operation removed and added on each side. Replay applies it idempotently.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartitionOp {
    pub kind: PartitionOpKind,
    pub partition_id: String,
    pub table_id: Uuid,
    pub removed: Vec<crate::manifest::ManifestPart>,
    pub added: Vec<crate::manifest::ManifestPart>,
    #[serde(default)]
    pub other_table_id: Option<Uuid>,
    #[serde(default)]
    pub other_removed: Vec<crate::manifest::ManifestPart>,
    #[serde(default)]
    pub other_added: Vec<crate::manifest::ManifestPart>,
}

/// One durable `ALTER … MODIFY COLUMN` (`T171`, `FR-CH-062`).
///
/// The record is written **before** any new part is published, and carries both
/// descriptors: a crash after the record but before the atomic part-set swap
/// is finished on boot by rewriting the live (old-schema) parts with `from`
/// domains into `to` domains. `to.schema_version` is what the manifest and every
/// rewritten part carry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlterSchema {
    pub from: ColumnarTableInfo,
    pub to: ColumnarTableInfo,
    /// The column ordinal and the old/new domains, kept explicit so recovery
    /// does not have to diff two descriptors to find what changed.
    pub columns: Vec<(u16, spacestorage_types::ValueDomain, spacestorage_types::ValueDomain)>,
}

/// One atomic insert transaction (`T193`, `FR-CH-156/158`).
///
/// The source block and every `MATERIALIZED VIEW` target block produced from it
/// share one `CCP1` record. They are appended together and made durable by the
/// same `fdatasync`, so recovery can never observe a source row without its
/// derived row. Each derived block carries its own target `table_id` and
/// `block_seq`, which is what makes replay idempotent per source block.
#[derive(Debug, Clone, PartialEq)]
pub struct InsertTransaction {
    pub source: InsertBlock,
    pub derived: Vec<DerivedInsert>,
}

/// One target block written by a materialized-view trigger.
#[derive(Debug, Clone, PartialEq)]
pub struct DerivedInsert {
    pub table_id: Uuid,
    pub block: InsertBlock,
}

impl Ccp1Record {
    /// Encode the envelope, body and CRC.
    pub fn encode(&self) -> Vec<u8> {
        let mut body = Vec::new();
        match &self.body {
            Ccp1Body::InsertBlock(block) => encode_insert(block, &mut body),
            Ccp1Body::CreateTable(create) => encode_create(create, &mut body),
            Ccp1Body::DropTable(drop) => {
                put_u64(&mut body, drop.schema_version);
            }
            Ccp1Body::MergeCommit(commit) => encode_merge(commit, &mut body),
            Ccp1Body::MutationCommand(command) => encode_mutation_command(command, &mut body),
            Ccp1Body::MutationPart(part) => encode_mutation_part(part, &mut body),
            Ccp1Body::RenameTables(rename) => encode_rename_tables(rename, &mut body),
            Ccp1Body::PartitionOp(op) => encode_partition_op(op, &mut body),
            Ccp1Body::AlterSchema(change) => encode_alter_schema(change, &mut body),
            Ccp1Body::InsertTransaction(transaction) => {
                encode_insert_transaction(transaction, &mut body)
            }
        }

        let mut out = Vec::with_capacity(body.len() + 64);
        out.extend_from_slice(&CCP1_MAGIC);
        put_u16(&mut out, CCP1_VERSION);
        out.push(self.kind());
        out.push(0); // flags
        out.extend_from_slice(self.table_id.as_bytes());
        out.extend_from_slice(self.command_id.as_bytes());
        put_u64(&mut out, self.lsn);
        put_u32(&mut out, body.len() as u32);
        out.extend_from_slice(&body);
        let crc = crc32fast::hash(&out);
        put_u32(&mut out, crc);
        out
    }

    /// Decode and validate one payload. A version or CRC failure is a
    /// quarantine naming the table, so recovery can stop just that table.
    pub fn decode(bytes: &[u8]) -> Result<Self, ColumnarError> {
        let mut cursor = 0usize;
        let magic = take(bytes, &mut cursor, 4, "<wal>")?;
        if magic != CCP1_MAGIC {
            return Err(ColumnarError::quarantine(
                "<wal>",
                QuarantineReason::BadMagic,
                format!("magic={magic:?}"),
            ));
        }
        let version = read_u16(bytes, &mut cursor, "<wal>")?;
        let kind = take(bytes, &mut cursor, 1, "<wal>")?[0];
        let _flags = take(bytes, &mut cursor, 1, "<wal>")?[0];
        let table_id = Uuid::from_slice(take(bytes, &mut cursor, 16, "<wal>")?).map_err(|_| {
            ColumnarError::quarantine("<wal>", QuarantineReason::BadLength, "table_id")
        })?;
        let command_id = Uuid::from_slice(take(bytes, &mut cursor, 16, "<wal>")?).map_err(|_| {
            ColumnarError::quarantine("<wal>", QuarantineReason::BadLength, "command_id")
        })?;
        let lsn = read_u64(bytes, &mut cursor, "<wal>")?;
        let body_len = read_u32(bytes, &mut cursor, "<wal>")? as usize;
        let body = take(bytes, &mut cursor, body_len, "<wal>")?;
        let stored_crc = read_u32(bytes, &mut cursor, "<wal>")?;
        if cursor != bytes.len() {
            return Err(ColumnarError::quarantine(
                format!("wal/{table_id}"),
                QuarantineReason::BadLength,
                format!("trailing bytes={}", bytes.len() - cursor),
            ));
        }
        let label = format!("wal/{table_id}");
        if crc32fast::hash(&bytes[..cursor - 4]) != stored_crc {
            return Err(ColumnarError::quarantine(
                label,
                QuarantineReason::BadCrc,
                format!("ccp1 crc32={stored_crc}"),
            ));
        }
        if version > CCP1_VERSION {
            // `T217`: a record written by a newer product version is an
            // incompatible upgrade. Silently skipping it would drop an
            // acknowledged write, so the table is refused by name instead.
            return Err(ColumnarError::future_version(
                label, version, CCP1_VERSION,
            ));
        }
        if version != CCP1_VERSION {
            return Err(ColumnarError::quarantine(
                label,
                QuarantineReason::BadVersion,
                format!("ccp1 version={version}"),
            ));
        }

        let body = match kind {
            KIND_INSERT_BLOCK => Ccp1Body::InsertBlock(decode_insert(body, &label)?),
            KIND_CREATE_TABLE => Ccp1Body::CreateTable(decode_create(body, &label)?),
            KIND_DROP_TABLE => {
                let mut body_cursor = 0usize;
                let schema_version = read_u64(body, &mut body_cursor, &label)?;
                if body_cursor != body.len() {
                    return Err(ColumnarError::quarantine(
                        label,
                        QuarantineReason::BadLength,
                        "drop_table trailing bytes",
                    ));
                }
                Ccp1Body::DropTable(DropTable { schema_version })
            }
            KIND_MERGE_COMMIT => Ccp1Body::MergeCommit(decode_merge(body, &label)?),
            KIND_MUTATION_COMMAND => {
                Ccp1Body::MutationCommand(decode_mutation_command(body, &label)?)
            }
            KIND_MUTATION_PART => Ccp1Body::MutationPart(decode_mutation_part(body, &label)?),
            KIND_RENAME_TABLES => {
                Ccp1Body::RenameTables(decode_rename_tables(body, &label)?)
            }
            KIND_PARTITION_OP => Ccp1Body::PartitionOp(decode_partition_op(body, &label)?),
            KIND_ALTER_SCHEMA => Ccp1Body::AlterSchema(decode_alter_schema(body, &label)?),
            KIND_INSERT_TRANSACTION => {
                Ccp1Body::InsertTransaction(decode_insert_transaction(body, &label)?)
            }
            other => {
                return Err(ColumnarError::quarantine(
                    label,
                    QuarantineReason::UnknownEncoding,
                    format!("ccp1 kind={other}"),
                ))
            }
        };
        Ok(Self {
            table_id,
            command_id,
            lsn,
            body,
        })
    }
}

/// A W3 domain whose parameters (precision, scale, mapping, timezone) do not fit
/// the compact tag + fixed width pair is written with this tag followed by a
/// length-prefixed JSON `ValueDomain`.
const EXTENDED_DOMAIN_TAG: u8 = 255;

fn domain_needs_json(domain: &spacestorage_types::ValueDomain) -> bool {
    matches!(
        domain,
        spacestorage_types::ValueDomain::DateTime64 { .. }
            | spacestorage_types::ValueDomain::Decimal { .. }
            | spacestorage_types::ValueDomain::Enum8 { .. }
            | spacestorage_types::ValueDomain::Enum16 { .. }
            | spacestorage_types::ValueDomain::Nullable { .. }
            | spacestorage_types::ValueDomain::LowCardinality { .. }
    )
}

fn encode_insert_transaction(transaction: &InsertTransaction, out: &mut Vec<u8>) {
    put_u32(out, transaction.derived.len() as u32);
    encode_block_frame(&transaction.source, out);
    for derived in &transaction.derived {
        out.extend_from_slice(derived.table_id.as_bytes());
        encode_block_frame(&derived.block, out);
    }
}

fn encode_block_frame(block: &InsertBlock, out: &mut Vec<u8>) {
    let mut encoded = Vec::new();
    encode_insert(block, &mut encoded);
    put_u32(out, encoded.len() as u32);
    out.extend_from_slice(&encoded);
}

fn decode_insert_transaction(
    body: &[u8],
    label: &str,
) -> Result<InsertTransaction, ColumnarError> {
    let mut cursor = 0usize;
    let derived_count = read_u32(body, &mut cursor, label)? as usize;
    let source = decode_block_frame(body, &mut cursor, label)?;
    let mut derived = Vec::with_capacity(derived_count);
    for _ in 0..derived_count {
        let table_id = Uuid::from_slice(take(body, &mut cursor, 16, label)?).map_err(|_| {
            ColumnarError::quarantine(label, QuarantineReason::BadLength, "derived table_id")
        })?;
        let block = decode_block_frame(body, &mut cursor, label)?;
        derived.push(DerivedInsert { table_id, block });
    }
    if cursor != body.len() {
        return Err(ColumnarError::quarantine(
            label,
            QuarantineReason::BadLength,
            "insert_transaction trailing bytes",
        ));
    }
    Ok(InsertTransaction { source, derived })
}

fn decode_block_frame(
    body: &[u8],
    cursor: &mut usize,
    label: &str,
) -> Result<InsertBlock, ColumnarError> {
    let len = read_u32(body, cursor, label)? as usize;
    let encoded = take(body, cursor, len, label)?;
    decode_insert(encoded, label)
}

fn encode_insert(block: &InsertBlock, out: &mut Vec<u8>) {
    put_u64(out, block.block_seq);
    put_u64(out, block.schema_version);
    put_str(out, &block.partition_id);
    put_u32(out, block.row_count);
    put_i64(out, block.min_ts.unwrap_or(i64::MIN));
    put_i64(out, block.max_ts.unwrap_or(i64::MAX));
    put_u16(out, block.columns.len() as u16);
    for (ordinal, column) in &block.columns {
        put_u16(out, *ordinal);
        match domain_tag(column.domain.clone()) {
            Some(tag) if !domain_needs_json(&column.domain) => {
                out.push(tag);
                put_u16(out, fixed_width(column.domain.clone()));
            }
            _ => {
                out.push(EXTENDED_DOMAIN_TAG);
                let json = serde_json::to_vec(&column.domain)
                    .expect("ValueDomain JSON encoding cannot fail");
                put_u32(out, json.len() as u32);
                out.extend_from_slice(&json);
            }
        }
        put_u32(out, column.plain.len() as u32);
        out.extend_from_slice(&column.plain);
        // Only a `Nullable` column has a bitmap. Old records predate every
        // nullable domain, so their payload still ends after `plain` and
        // remains decodable (`025` T164).
        if column.domain.is_nullable() {
            match &column.nulls {
                None => put_u32(out, 0),
                Some(bitmap) => {
                    put_u32(out, bitmap.len() as u32);
                    out.extend_from_slice(bitmap);
                }
            }
        }
    }
}

fn decode_insert(body: &[u8], label: &str) -> Result<InsertBlock, ColumnarError> {
    let mut cursor = 0usize;
    let block_seq = read_u64(body, &mut cursor, label)?;
    let schema_version = read_u64(body, &mut cursor, label)?;
    let partition_id = read_str(body, &mut cursor, label)?;
    let row_count = read_u32(body, &mut cursor, label)?;
    let min_ts = read_i64(body, &mut cursor, label)?;
    let max_ts = read_i64(body, &mut cursor, label)?;
    let column_count = read_u16(body, &mut cursor, label)?;
    let mut columns = BTreeMap::new();
    for _ in 0..column_count {
        let ordinal = read_u16(body, &mut cursor, label)?;
        let tag = take(body, &mut cursor, 1, label)?[0];
        let domain = if tag == EXTENDED_DOMAIN_TAG {
            let json_len = read_u32(body, &mut cursor, label)? as usize;
            let json = take(body, &mut cursor, json_len, label)?;
            serde_json::from_slice(json).map_err(|error| {
                ColumnarError::quarantine(
                    label,
                    QuarantineReason::UnknownEncoding,
                    format!("extended domain json: {error}"),
                )
            })?
        } else {
            let fixed_len = read_u16(body, &mut cursor, label)?;
            domain_from_tag(tag, fixed_len).ok_or_else(|| {
                ColumnarError::quarantine(
                    label,
                    QuarantineReason::UnknownEncoding,
                    format!("domain_tag={tag}"),
                )
            })?
        };
        let plain_len = read_u32(body, &mut cursor, label)? as usize;
        let plain = take(body, &mut cursor, plain_len, label)?.to_vec();
        let nulls = if domain.is_nullable() {
            let null_len = read_u32(body, &mut cursor, label)? as usize;
            if null_len == 0 {
                None
            } else {
                Some(take(body, &mut cursor, null_len, label)?.to_vec())
            }
        } else {
            None
        };
        columns.insert(
            ordinal,
            BlockColumn {
                column_id: ordinal,
                domain,
                plain,
                nulls,
            },
        );
    }
    if cursor != body.len() {
        return Err(ColumnarError::quarantine(
            label,
            QuarantineReason::BadLength,
            format!("insert_block trailing bytes={}", body.len() - cursor),
        ));
    }
    Ok(InsertBlock {
        block_seq,
        schema_version,
        partition_id,
        row_count,
        columns,
        min_ts: (min_ts != i64::MIN).then_some(min_ts),
        max_ts: (max_ts != i64::MAX).then_some(max_ts),
    })
}

fn encode_create(create: &CreateTable, out: &mut Vec<u8>) {
    put_u64(out, create.schema_version);
    let json = serde_json::to_vec(&create.descriptor).unwrap_or_default();
    put_u32(out, json.len() as u32);
    out.extend_from_slice(&json);
}

fn decode_create(body: &[u8], label: &str) -> Result<CreateTable, ColumnarError> {
    let mut cursor = 0usize;
    let schema_version = read_u64(body, &mut cursor, label)?;
    let json_len = read_u32(body, &mut cursor, label)? as usize;
    let json = take(body, &mut cursor, json_len, label)?;
    if cursor != body.len() {
        return Err(ColumnarError::quarantine(
            label,
            QuarantineReason::BadLength,
            "create_table trailing bytes",
        ));
    }
    let descriptor = serde_json::from_slice(json).map_err(|error| {
        ColumnarError::quarantine(
            label,
            QuarantineReason::BadLength,
            format!("descriptor json: {error}"),
        )
    })?;
    Ok(CreateTable {
        schema_version,
        descriptor,
    })
}

fn encode_merge(commit: &MergeCommit, out: &mut Vec<u8>) {
    out.extend_from_slice(commit.job_id.as_bytes());
    put_str(out, &commit.output_part_name);
    put_str(out, &commit.output_partition);
    out.push(commit.output_level);
    put_u64(out, commit.output_seq);
    put_u64(out, commit.output_rows);
    put_u64(out, commit.output_bytes);
    put_u32(out, commit.output_footer_crc32);
    put_u64(out, commit.output_flushed_lsn);
    put_u16(out, commit.inputs.len() as u16);
    for input in &commit.inputs {
        put_str(out, input);
    }
}

fn decode_merge(body: &[u8], label: &str) -> Result<MergeCommit, ColumnarError> {
    let mut cursor = 0usize;
    let job_id = Uuid::from_slice(take(body, &mut cursor, 16, label)?).map_err(|_| {
        ColumnarError::quarantine(label, QuarantineReason::BadLength, "job_id")
    })?;
    let output_part_name = read_str(body, &mut cursor, label)?;
    let output_partition = read_str(body, &mut cursor, label)?;
    let output_level = take(body, &mut cursor, 1, label)?[0];
    let output_seq = read_u64(body, &mut cursor, label)?;
    let output_rows = read_u64(body, &mut cursor, label)?;
    let output_bytes = read_u64(body, &mut cursor, label)?;
    let output_footer_crc32 = read_u32(body, &mut cursor, label)?;
    let output_flushed_lsn = read_u64(body, &mut cursor, label)?;
    let input_count = read_u16(body, &mut cursor, label)?;
    let mut inputs = Vec::with_capacity(input_count as usize);
    for _ in 0..input_count {
        inputs.push(read_str(body, &mut cursor, label)?);
    }
    if cursor != body.len() {
        return Err(ColumnarError::quarantine(
            label,
            QuarantineReason::BadLength,
            "merge_commit trailing bytes",
        ));
    }
    Ok(MergeCommit {
        job_id,
        output_part_name,
        output_partition,
        output_level,
        output_seq,
        output_rows,
        output_bytes,
        output_footer_crc32,
        output_flushed_lsn,
        inputs,
    })
}

fn encode_mutation_command(command: &MutationCommand, out: &mut Vec<u8>) {
    encode_json(command, out);
}

fn decode_mutation_command(
    body: &[u8],
    label: &str,
) -> Result<MutationCommand, ColumnarError> {
    decode_json(body, label, "mutation_command")
}

fn encode_mutation_part(part: &MutationPart, out: &mut Vec<u8>) {
    encode_json(part, out);
}

fn decode_mutation_part(body: &[u8], label: &str) -> Result<MutationPart, ColumnarError> {
    decode_json(body, label, "mutation_part")
}

fn encode_rename_tables(rename: &RenameTables, out: &mut Vec<u8>) {
    encode_json(rename, out);
}

fn decode_rename_tables(body: &[u8], label: &str) -> Result<RenameTables, ColumnarError> {
    decode_json(body, label, "rename_tables")
}

fn encode_partition_op(op: &PartitionOp, out: &mut Vec<u8>) {
    encode_json(op, out);
}

fn decode_partition_op(body: &[u8], label: &str) -> Result<PartitionOp, ColumnarError> {
    decode_json(body, label, "partition_op")
}

fn encode_alter_schema(change: &AlterSchema, out: &mut Vec<u8>) {
    encode_json(change, out);
}

fn decode_alter_schema(body: &[u8], label: &str) -> Result<AlterSchema, ColumnarError> {
    decode_json(body, label, "alter_schema")
}

fn encode_json<T: Serialize>(value: &T, out: &mut Vec<u8>) {
    let json = serde_json::to_vec(value).unwrap_or_default();
    put_u32(out, json.len() as u32);
    out.extend_from_slice(&json);
}

fn decode_json<T: for<'de> Deserialize<'de>>(
    body: &[u8],
    label: &str,
    what: &str,
) -> Result<T, ColumnarError> {
    let mut cursor = 0usize;
    let len = read_u32(body, &mut cursor, label)? as usize;
    let json = take(body, &mut cursor, len, label)?;
    if cursor != body.len() {
        return Err(ColumnarError::quarantine(
            label,
            QuarantineReason::BadLength,
            format!("{what} trailing bytes={}", body.len() - cursor),
        ));
    }
    serde_json::from_slice(json).map_err(|error| {
        ColumnarError::quarantine(
            label,
            QuarantineReason::BadLength,
            format!("{what} json: {error}"),
        )
    })
}

// -- byte helpers -----------------------------------------------------------

fn put_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_i64(out: &mut Vec<u8>, value: i64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_str(out: &mut Vec<u8>, value: &str) {
    put_u16(out, value.len() as u16);
    out.extend_from_slice(value.as_bytes());
}

fn take<'a>(
    bytes: &'a [u8],
    cursor: &mut usize,
    len: usize,
    label: &str,
) -> Result<&'a [u8], ColumnarError> {
    let end = cursor.checked_add(len).ok_or_else(|| {
        ColumnarError::quarantine(label, QuarantineReason::BadLength, "offset overflow")
    })?;
    if end > bytes.len() {
        return Err(ColumnarError::quarantine(
            label,
            QuarantineReason::BadLength,
            format!("short read at {cursor}: need {len}, have {}", bytes.len()),
        ));
    }
    let out = &bytes[*cursor..end];
    *cursor = end;
    Ok(out)
}

fn read_u16(bytes: &[u8], cursor: &mut usize, label: &str) -> Result<u16, ColumnarError> {
    Ok(u16::from_le_bytes(
        take(bytes, cursor, 2, label)?.try_into().unwrap(),
    ))
}

fn read_u32(bytes: &[u8], cursor: &mut usize, label: &str) -> Result<u32, ColumnarError> {
    Ok(u32::from_le_bytes(
        take(bytes, cursor, 4, label)?.try_into().unwrap(),
    ))
}

fn read_u64(bytes: &[u8], cursor: &mut usize, label: &str) -> Result<u64, ColumnarError> {
    Ok(u64::from_le_bytes(
        take(bytes, cursor, 8, label)?.try_into().unwrap(),
    ))
}

fn read_i64(bytes: &[u8], cursor: &mut usize, label: &str) -> Result<i64, ColumnarError> {
    Ok(i64::from_le_bytes(
        take(bytes, cursor, 8, label)?.try_into().unwrap(),
    ))
}

fn read_str(bytes: &[u8], cursor: &mut usize, label: &str) -> Result<String, ColumnarError> {
    let len = read_u16(bytes, cursor, label)? as usize;
    let raw = take(bytes, cursor, len, label)?;
    String::from_utf8(raw.to_vec()).map_err(|_| {
        ColumnarError::quarantine(label, QuarantineReason::BadLength, "string utf8")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plain::{encode_column, decode_column};
    use spacestorage_query::columnar_ir::{
        ColumnDef, PartitionSpec, TableSource,
    };
    use spacestorage_query::relational::LiteralValue;
    use spacestorage_types::ValueDomain;
    use std::collections::BTreeMap;

    fn table_id() -> Uuid {
        Uuid::from_u128(0x1234)
    }

    fn insert() -> Ccp1Record {
        let ids: Vec<LiteralValue> = (0..3).map(LiteralValue::UInt).collect();
        let names: Vec<LiteralValue> = (0..3)
            .map(|row| LiteralValue::String(format!("n{row}")))
            .collect();
        Ccp1Record {
            table_id: table_id(),
            command_id: Uuid::from_u128(0xabc),
            lsn: 42,
            body: Ccp1Body::InsertBlock(InsertBlock {
                block_seq: 7,
                schema_version: 1,
                partition_id: "202601".into(),
                row_count: 3,
                columns: BTreeMap::from([
                    (
                        0,
                        BlockColumn {
                            column_id: 0,
                            domain: ValueDomain::Uint64,
                            plain: encode_column(ValueDomain::Uint64, &ids).unwrap(),
                            nulls: None,
                        },
                    ),
                    (
                        1,
                        BlockColumn {
                            column_id: 1,
                            domain: ValueDomain::Utf8,
                            plain: encode_column(ValueDomain::Utf8, &names).unwrap(),
                            nulls: None,
                        },
                    ),
                ]),
                min_ts: Some(10),
                max_ts: Some(20),
            }),
        }
    }

    fn descriptor() -> ColumnarTableInfo {
        ColumnarTableInfo {
            table_id: table_id(),
            namespace: "ns".into(),
            database: "default".into(),
            name: "events".into(),
            engine: "MergeTree".into(),
            columns: vec![ColumnDef {
                name: "id".into(),
                ordinal: 0,
                domain: ValueDomain::Uint64,
                nullable: false,
                default: None,
                comment: None,
                codec: None,
            }],
            order_by: vec!["id".into()],
            primary_key: vec!["id".into()],
            partition_by: PartitionSpec::None,
            schema_version: 1,
            index_granularity: 8192,
            settings: BTreeMap::new(),
            create_query: "CREATE TABLE events (id UInt64) ENGINE=MergeTree ORDER BY id".into(),
            sample_by: None,
            source: TableSource::User {
                database: "default".into(),
                table: "events".into(),
            },
        }
    }

    fn create() -> Ccp1Record {
        Ccp1Record {
            table_id: table_id(),
            command_id: Uuid::from_u128(0xdef),
            lsn: 1,
            body: Ccp1Body::CreateTable(CreateTable {
                schema_version: 1,
                descriptor: descriptor(),
            }),
        }
    }

    fn drop_table() -> Ccp1Record {
        Ccp1Record {
            table_id: table_id(),
            command_id: Uuid::from_u128(0x555),
            lsn: 2,
            body: Ccp1Body::DropTable(DropTable { schema_version: 1 }),
        }
    }

    fn merge() -> Ccp1Record {
        Ccp1Record {
            table_id: table_id(),
            command_id: Uuid::from_u128(0x777),
            lsn: 9,
            body: Ccp1Body::MergeCommit(MergeCommit {
                job_id: Uuid::from_u128(0x999),
                output_part_name: "202601/1-12.part".into(),
                output_partition: "202601".into(),
                output_level: 1,
                output_seq: 12,
                output_rows: 100,
                output_bytes: 4096,
                output_footer_crc32: 0xdead_beef,
                output_flushed_lsn: 8,
                inputs: vec!["202601/0-3.part".into(), "202601/0-4.part".into()],
            }),
        }
    }

    fn partition_part(name: &str, seq: u64) -> crate::manifest::ManifestPart {
        crate::manifest::ManifestPart {
            part_name: name.into(),
            partition_id: "202601".into(),
            level: 0,
            seq,
            rows: 3,
            bytes: 128,
            min_key: Some(vec![1, 2]),
            max_key: Some(vec![3, 4]),
            min_ts: Some(10),
            max_ts: Some(20),
            flushed_lsn: 5,
            footer_crc32: 0x1234_5678,
        }
    }

    fn rename_tables() -> Ccp1Record {
        use spacestorage_query::relational::{RenameTableOp, TableIdentity};
        let from = TableIdentity {
            database: "default".into(),
            table: "a".into(),
            table_id: table_id(),
        };
        let to = TableIdentity {
            database: "default".into(),
            table: "b".into(),
            table_id: table_id(),
        };
        Ccp1Record {
            table_id: table_id(),
            command_id: Uuid::from_u128(0x811),
            lsn: 11,
            body: Ccp1Body::RenameTables(RenameTables {
                pairs: vec![RenameTableOp { from, to }],
            }),
        }
    }

    fn partition_op() -> Ccp1Record {
        Ccp1Record {
            table_id: table_id(),
            command_id: Uuid::from_u128(0x812),
            lsn: 12,
            body: Ccp1Body::PartitionOp(PartitionOp {
                kind: PartitionOpKind::Move,
                partition_id: "202601".into(),
                table_id: table_id(),
                removed: vec![partition_part("202601/0-7.part", 7)],
                added: vec![partition_part("202601/0-8.part", 8)],
                other_table_id: Some(Uuid::from_u128(0x9999)),
                other_removed: vec![],
                other_added: vec![partition_part("202601/0-9.part", 9)],
            }),
        }
    }

    /// T158a/T158f: the rename and partition-op records round-trip and use the
    /// `Put` record type like every other `CCP1` payload.
    #[test]
    fn rename_and_partition_op_records_round_trip() {
        for record in [rename_tables(), partition_op()] {
            let bytes = record.encode();
            let decoded = Ccp1Record::decode(&bytes).unwrap();
            assert_eq!(decoded, record, "kind={}", record.kind());
            assert_eq!(record.record_type(), WalRecordType::Put);
        }
        assert_eq!(rename_tables().kind(), KIND_RENAME_TABLES);
        assert_eq!(partition_op().kind(), KIND_PARTITION_OP);
        assert_eq!(
            partition_op().other_table_id(),
            Some(Uuid::from_u128(0x9999))
        );
    }

    /// T058: every record kind round-trips and uses `WalRecordType::Put`.
    #[test]
    fn ccp1_round_trips_every_record_kind() {
        for record in [insert(), create(), drop_table(), merge()] {
            let bytes = record.encode();
            let decoded = Ccp1Record::decode(&bytes).unwrap();
            assert_eq!(decoded, record, "kind={}", record.kind());
            assert_eq!(record.record_type(), WalRecordType::Put);
            assert_eq!(decoded.table_id, table_id());
        }
    }

    /// T058/T217: a version mismatch quarantines the record and names the table
    /// so recovery can stop only that table. A version **above** this build's is
    /// an upgrade incompatibility (refused), not damage (quarantined).
    #[test]
    fn ccp1_version_mismatch_quarantines_the_record_and_stops_the_table() {
        let mut bytes = insert().encode();
        bytes[4..6].copy_from_slice(&2u16.to_le_bytes());
        let crc = crc32fast::hash(&bytes[..bytes.len() - 4]);
        let len = bytes.len();
        bytes[len - 4..].copy_from_slice(&crc.to_le_bytes());
        let error = Ccp1Record::decode(&bytes).unwrap_err();
        assert!(error.is_future_version(), "{error}");
        assert_eq!(error.name(), "incompatible_format_version");
        assert!(error.to_string().contains("supported:1"), "{error}");

        // A tampered version inside the readable range stays a quarantine that
        // names the table.
        let mut bytes = insert().encode();
        bytes[4..6].copy_from_slice(&0u16.to_le_bytes());
        let crc = crc32fast::hash(&bytes[..bytes.len() - 4]);
        let len = bytes.len();
        bytes[len - 4..].copy_from_slice(&crc.to_le_bytes());
        let error = Ccp1Record::decode(&bytes).unwrap_err();
        assert_eq!(
            error.quarantine_reason(),
            Some(QuarantineReason::BadVersion),
            "{error}"
        );
        match &error {
            ColumnarError::Quarantine { part, .. } => {
                assert!(part.contains(&table_id().to_string()), "{part}");
            }
            other => panic!("expected quarantine, got {other:?}"),
        }
    }

    /// T058: the insert block's plain columns are the part column codec.
    #[test]
    fn insert_block_plain_columns_are_the_same_codec_as_part_columns() {
        let record = insert();
        let bytes = record.encode();
        let decoded = Ccp1Record::decode(&bytes).unwrap();
        let block = decoded.insert_block().unwrap();
        for (ordinal, column) in &block.columns {
            let values = decode_column(column.domain.clone(), &column.plain, block.row_count as usize)
                .unwrap();
            let reencoded = encode_column(column.domain.clone(), &values).unwrap();
            assert_eq!(&reencoded, &column.plain, "ordinal={ordinal}");
        }
    }

    /// A corrupted payload is a CRC quarantine, never a partial record.
    #[test]
    fn corrupt_ccp1_crc_is_quarantined() {
        let mut bytes = insert().encode();
        let last = bytes.len() - 6;
        bytes[last] ^= 0xff;
        let error = Ccp1Record::decode(&bytes).unwrap_err();
        assert_eq!(
            error.quarantine_reason(),
            Some(QuarantineReason::BadCrc),
            "{error}"
        );
    }
}
