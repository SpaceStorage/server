//! Immutable part transfer between real nodes (`025` W4 `T184`,
//! `FR-CH-086/142/152`).
//!
//! A part is opaque bytes whose footer binds `table_id`, `part_name`,
//! `schema_version`, `partition_id`, `level`, `seq` and the row count. This
//! module moves those bytes over a dedicated internode frame
//! (`MSG_PART_TRANSFER`), verifies **before** publishing:
//!
//! * the whole-part digest (CRC32 over every byte),
//! * `footer_crc32` and every block CRC,
//! * the identity fields against the receiver's table descriptor.
//!
//! A transfer writes `<part>.part.partial` plus a JSON resume sidecar, then
//! renames and publishes through the same durable manifest path the local
//! writer uses. A dropped connection resumes from the recorded offset/digest;
//! a source whose bytes changed is refused (`part_source_changed`) because a
//! part is immutable once published. An aborted transfer leaves only an
//! unreferenced partial file that boot recovery reaps (`recovery.rs`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use spacestorage_internode::{decode_frame, encode_frame, registry, FrameError};
use spacestorage_query::columnar_ir::ColumnarTableInfo;
use spacestorage_query::ExecError;
use spacestorage_types::ValueDomain;

use crate::engine::{part_name, ColumnarEngine, TableRuntime};
use crate::error::ColumnarError;
use crate::manifest::ManifestPart;
use crate::part::reader::PartReader;

/// Blocking-seam site names; the transfer never runs file IO on a worker.
pub const PART_TRANSFER_READ_SITE: &str = "columnar_part_transfer_read";
pub const PART_TRANSFER_WRITE_SITE: &str = "columnar_part_transfer_write";
pub const PART_TRANSFER_PUBLISH_SITE: &str = "columnar_part_transfer_publish";

/// The byte suffix of an in-flight part. It does not end in `.part`, so it is
/// never visible; boot recovery reaps the unreferenced file.
pub const PARTIAL_SUFFIX: &str = ".part.partial";
/// The resume sidecar suffix.
pub const PARTIAL_STATE_SUFFIX: &str = ".part.partial.json";

/// Identity binding of one immutable part (`FR-CH-152`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartIdentity {
    pub table_id: Uuid,
    pub part_name: String,
    pub schema_version: u64,
    pub partition_id: String,
    pub level: u8,
    pub seq: u64,
    pub rows: u64,
    pub footer_crc32: u32,
}

/// One part-transfer request. `offset` resumes a partial transfer; the sender
/// refuses an `expected_digest` that no longer matches the immutable source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartTransferRequest {
    pub namespace: String,
    pub database: String,
    pub table: String,
    pub identity: PartIdentity,
    pub offset: u64,
    #[serde(default)]
    pub expected_digest: u64,
    #[serde(default)]
    pub max_bytes: u64,
}

/// One sender chunk. `bytes` is `part[offset .. offset+len]`; the receiver
/// appends it, never publishes it before the final verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartTransferChunk {
    pub ok: bool,
    #[serde(default)]
    pub error_code: u32,
    #[serde(default)]
    pub error_name: String,
    #[serde(default)]
    pub error: Option<String>,
    pub identity: PartIdentity,
    pub total_len: u64,
    /// CRC32 over the whole immutable part image.
    pub digest: u64,
    pub offset: u64,
    /// CRC32 over every `SSB1` block image, in file order.
    pub block_crc32s: Vec<u32>,
    #[serde(default)]
    pub bytes: Vec<u8>,
    #[serde(default)]
    pub eof: bool,
}

/// What a receiver did with one chunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PartApply {
    /// The part is now in the durable manifest (or was already).
    Complete(PartTransferOutcome),
    /// More bytes are required; the offset/digest are durable for resume.
    Partial {
        offset: u64,
        total_len: u64,
        digest: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartTransferOutcome {
    pub identity: PartIdentity,
    pub digest: u64,
    pub published: bool,
    pub already_present: bool,
}

/// Resume options. `max_chunk` bounds one frame; `stop_after_bytes` is a test
/// seam for a dropped connection. The partial state is durable either way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartPullOptions {
    pub max_chunk: u64,
    pub stop_after_bytes: Option<u64>,
}

impl Default for PartPullOptions {
    fn default() -> Self {
        Self {
            max_chunk: 256 * 1024,
            stop_after_bytes: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PartPullResult {
    Complete(PartTransferOutcome),
    Interrupted {
        offset: u64,
        total_len: u64,
        digest: u64,
    },
}

// ---------------------------------------------------------------------------
// Transport seam
// ---------------------------------------------------------------------------

/// One reachable peer for part transfer. The in-process implementation drives a
/// real [`ColumnarEngine`]; a production implementation wraps the same
/// `encode_frame`/`decode_frame` bytes over a TCP stream.
#[async_trait]
pub trait PartTransferEndpoint: Send + Sync {
    async fn transfer_frame(&self, request: &[u8]) -> Result<Vec<u8>, ExecError>;
}

/// The set of peers a node can transfer parts to/from, keyed by control-plane
/// node id. An absent endpoint is a down node, never a silent success.
#[derive(Clone, Default)]
pub struct PartTransferFabric {
    endpoints: Arc<RwLock<BTreeMap<Uuid, Arc<dyn PartTransferEndpoint>>>>,
}

impl PartTransferFabric {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn attach(&self, node_id: Uuid, endpoint: Arc<dyn PartTransferEndpoint>) {
        self.endpoints.write().insert(node_id, endpoint);
    }

    pub fn detach(&self, node_id: Uuid) {
        self.endpoints.write().remove(&node_id);
    }

    pub fn endpoint(&self, node_id: Uuid) -> Option<Arc<dyn PartTransferEndpoint>> {
        self.endpoints.read().get(&node_id).cloned()
    }

    pub fn len(&self) -> usize {
        self.endpoints.read().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A part-transfer peer backed by one local engine and one tenant namespace.
pub struct LocalPartEndpoint {
    engine: Arc<ColumnarEngine>,
    namespace: String,
}

impl LocalPartEndpoint {
    pub fn new(engine: Arc<ColumnarEngine>, namespace: impl Into<String>) -> Self {
        Self {
            engine,
            namespace: namespace.into(),
        }
    }
}

fn frame_error(error: FrameError) -> ExecError {
    ColumnarError::bad_argument("internode_frame", format!("{error}")).into()
}

fn close_chunk(error: &ExecError, identity: PartIdentity) -> PartTransferChunk {
    let (code, name) = match error {
        ExecError::Msg(message) => {
            let code = message
                .strip_prefix("clickhouse_code=")
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|code| code.parse::<u32>().ok())
                .unwrap_or(1000);
            let name = message
                .split("name=")
                .nth(1)
                .and_then(|rest| rest.split_whitespace().next())
                .unwrap_or("poco_exception")
                .to_string();
            (code, name)
        }
        _ => (1000, "poco_exception".to_string()),
    };
    PartTransferChunk {
        ok: false,
        error_code: code,
        error_name: name,
        error: Some(error.to_string()),
        identity,
        total_len: 0,
        digest: 0,
        offset: 0,
        block_crc32s: Vec::new(),
        bytes: Vec::new(),
        eof: false,
    }
}

#[async_trait]
impl PartTransferEndpoint for LocalPartEndpoint {
    async fn transfer_frame(&self, request: &[u8]) -> Result<Vec<u8>, ExecError> {
        let (frame, used) = decode_frame(request).map_err(frame_error)?;
        if used != request.len() {
            return Err(ColumnarError::bad_argument(
                "internode_frame",
                "trailing bytes after the part-transfer request frame",
            )
            .into());
        }
        if frame.version != spacestorage_internode::CURRENT_VERSION {
            return Err(ColumnarError::bad_argument(
                "internode_frame",
                format!("internode frame version {} is not current", frame.version),
            )
            .into());
        }
        if frame.msg_type != registry::MSG_PART_TRANSFER {
            return Err(ColumnarError::bad_argument(
                "internode_frame",
                format!("message type {} is not a part-transfer request", frame.msg_type),
            )
            .into());
        }
        let request: PartTransferRequest =
            serde_json::from_slice(&frame.payload).map_err(|error| {
                ColumnarError::bad_argument("part_transfer_request", error.to_string())
            })?;
        if request.namespace != self.namespace {
            return Err(ColumnarError::refused(
                497,
                "access_denied",
                format!(
                    "part-transfer endpoint serves namespace {}, not {}",
                    self.namespace, request.namespace
                ),
            )
            .into());
        }
        let identity = request.identity.clone();
        let chunk = match self
            .engine
            .serve_part_transfer(&request.namespace, &request.database, &request.table, &request)
            .await
        {
            Ok(chunk) => chunk,
            Err(error) => close_chunk(&error, identity),
        };
        let payload = serde_json::to_vec(&chunk)
            .map_err(|error| ColumnarError::bad_argument("part_transfer_chunk", error.to_string()))?;
        Ok(encode_frame(registry::MSG_PART_TRANSFER_ACK, &payload))
    }
}

// ---------------------------------------------------------------------------
// Sender
// ---------------------------------------------------------------------------

impl ColumnarEngine {
    /// The published parts of one table, as identity records. The source queue
    /// (T185) reads this to decide what to replicate.
    pub async fn published_parts(
        &self,
        namespace: &str,
        database: &str,
        table: &str,
    ) -> Result<Vec<PartIdentity>, ExecError> {
        let info = self.catalog().lookup(namespace, Some(database), table)?;
        let runtime = self.runtime(&info).await?;
        let manifest = runtime.manifest.pin();
        let mut out = Vec::with_capacity(manifest.parts.len());
        for part in &manifest.parts {
            out.push(PartIdentity {
                table_id: info.table_id,
                part_name: part.part_name.clone(),
                schema_version: info.schema_version,
                partition_id: part.partition_id.clone(),
                level: part.level,
                seq: part.seq,
                rows: part.rows,
                footer_crc32: part.footer_crc32,
            });
        }
        Ok(out)
    }

    /// Serve one chunk of an immutable part. The identity is checked against the
    /// part's own footer and the manifest before a byte leaves the node.
    pub async fn serve_part_transfer(
        &self,
        namespace: &str,
        database: &str,
        table: &str,
        request: &PartTransferRequest,
    ) -> Result<PartTransferChunk, ExecError> {
        let info = self.catalog().lookup(namespace, Some(database), table)?;
        let runtime = self.runtime(&info).await?;
        if request.identity.table_id != info.table_id {
            return Err(part_refusal(
                "part_table_mismatch",
                format!(
                    "part {} is claimed for table_id {} but {database}.{table} is {}",
                    request.identity.part_name, request.identity.table_id, info.table_id
                ),
            ));
        }
        let manifest = runtime.manifest.pin();
        let part = manifest
            .parts
            .iter()
            .find(|part| part.part_name == request.identity.part_name)
            .ok_or_else(|| {
                ColumnarError::refused(
                    36,
                    "part_unknown",
                    format!(
                        "part {} is not in the manifest of {database}.{table}",
                        request.identity.part_name
                    ),
                )
            })?
            .clone();
        if part.footer_crc32 != request.identity.footer_crc32
            || part.level != request.identity.level
            || part.seq != request.identity.seq
            || part.partition_id != request.identity.partition_id
            || part.rows != request.identity.rows
            || info.schema_version != request.identity.schema_version
        {
            return Err(part_refusal(
                "part_identity_mismatch",
                format!("part {} identity does not match the source", part.part_name),
            ));
        }
        if part_name(&part.partition_id, part.level, part.seq) != part.part_name {
            return Err(part_refusal(
                "part_name_mismatch",
                format!("part name {} is not canonical", part.part_name),
            ));
        }
        let path = runtime.dir.join(&part.part_name);
        let read_dir = runtime.dir.clone();
        let read_name = part.part_name.clone();
        let bytes = spacestorage_storage::blocking::offload(
            self.seam_log(),
            PART_TRANSFER_READ_SITE,
            move || -> Result<Vec<u8>, ColumnarError> {
                let path = read_dir.join(&read_name);
                std::fs::read(&path).map_err(|error| {
                    ColumnarError::bad_argument(
                        "part_transfer_read",
                        format!("cannot read part {read_name}: {error}"),
                    )
                })
            },
        )
        .await
        .map_err(|error| ColumnarError::Storage(error.to_string()))?
        .map_err(ExecError::from)?;
        let reader = PartReader::from_bytes(bytes.clone()).map_err(|error| {
            part_refusal("part_source_corrupt", format!("{error}"))
        })?;
        let footer = reader.footer();
        if footer.table_id != info.table_id
            || footer.schema_version != info.schema_version
            || footer.level != part.level
            || footer.seq != part.seq
            || footer.partition_id != part.partition_id
            || footer.row_count != part.rows
            || footer.footer_crc32 != part.footer_crc32
            || reader.header().part_name != part.part_name
        {
            return Err(part_refusal(
                "part_source_identity",
                format!("part {} footer disagrees with the manifest", part.part_name),
            ));
        }
        let digest = crc32fast::hash(&bytes) as u64;
        if request.expected_digest != 0 && request.expected_digest != digest {
            return Err(part_refusal(
                "part_source_changed",
                format!(
                    "part {} changed since the transfer started; an immutable part is never replaced",
                    part.part_name
                ),
            ));
        }
        let total_len = bytes.len() as u64;
        if request.offset > total_len {
            return Err(part_refusal(
                "part_transfer_offset",
                format!(
                    "offset {} is past the {total_len}-byte part {}",
                    request.offset, part.part_name
                ),
            ));
        }
        let max = if request.max_bytes == 0 {
            256 * 1024
        } else {
            request.max_bytes.min(8 * 1024 * 1024) as usize
        };
        let start = request.offset as usize;
        let end = start.saturating_add(max).min(bytes.len());
        let block_crc32s: Vec<u32> = reader
            .marks()
            .iter()
            .map(|mark| {
                let from = mark.offset as usize;
                let to = from.saturating_add(mark.block_len as usize).min(bytes.len());
                crc32fast::hash(&bytes[from..to])
            })
            .collect();
        Ok(PartTransferChunk {
            ok: true,
            error_code: 0,
            error_name: String::new(),
            error: None,
            identity: request.identity.clone(),
            total_len,
            digest,
            offset: request.offset,
            block_crc32s,
            bytes: bytes[start..end].to_vec(),
            eof: end == bytes.len(),
        })
    }
}

fn part_refusal(name: &'static str, detail: impl std::fmt::Display) -> ExecError {
    ColumnarError::bad_argument(name, detail.to_string()).into()
}

// ---------------------------------------------------------------------------
// Receiver
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PartialState {
    identity: PartIdentity,
    digest: u64,
    total_len: u64,
    offset: u64,
}

impl ColumnarEngine {
    /// The durable resume point the receiver recorded for one part, if a
    /// partial transfer of it is on disk (`FR-CH-142`).
    pub async fn part_resume_state(
        &self,
        namespace: &str,
        database: &str,
        table: &str,
        identity: &PartIdentity,
    ) -> Result<Option<PartResumeState>, ExecError> {
        let info = self.catalog().lookup(namespace, Some(database), table)?;
        let runtime = self.runtime(&info).await?;
        let paths = PartialPaths::new(&runtime, &identity.part_name);
        let Some(state) = read_state(&paths.state)? else {
            return Ok(None);
        };
        if state.identity != *identity {
            return Ok(None);
        }
        Ok(Some(PartResumeState {
            offset: state.offset,
            total_len: state.total_len,
            digest: state.digest,
        }))
    }

    /// Apply one sender chunk. The first chunk may be a resume; the sidecar and
    /// the partial file are the durable state. Nothing is published until the
    /// whole image and every checksum/identity check passes.
    pub async fn apply_part_chunk(
        &self,
        namespace: &str,
        database: &str,
        table: &str,
        chunk: PartTransferChunk,
    ) -> Result<PartApply, ExecError> {
        if !chunk.ok {
            return Err(ColumnarError::refused(
                u16::try_from(chunk.error_code).unwrap_or(1000).max(1),
                "part_transfer_source",
                chunk
                    .error
                    .clone()
                    .unwrap_or_else(|| chunk.error_name.clone()),
            )
            .into());
        }
        let info = self.catalog().lookup(namespace, Some(database), table)?;
        let runtime = self.runtime(&info).await?;
        self.verify_receiver_identity(&info, &chunk.identity)?;

        // Idempotency: the exact part is already audible, so a retried transfer
        // is a success that publishes nothing.
        let manifest = runtime.manifest.pin();
        if let Some(existing) = manifest
            .parts
            .iter()
            .find(|part| part.part_name == chunk.identity.part_name)
        {
            if existing.footer_crc32 == chunk.identity.footer_crc32
                && existing.level == chunk.identity.level
                && existing.seq == chunk.identity.seq
                && existing.partition_id == chunk.identity.partition_id
                && existing.rows == chunk.identity.rows
            {
                // The part is already audible; still fence the local sequence
                // allocator so a later flush cannot mint this name again.
                runtime.guard.advance_part_seq(existing.seq.saturating_add(1));
                return Ok(PartApply::Complete(PartTransferOutcome {
                    identity: chunk.identity,
                    digest: chunk.digest,
                    published: false,
                    already_present: true,
                }));
            }
            return Err(part_refusal(
                "part_identity_mismatch",
                format!(
                    "part {} is already published with a different identity; an immutable part is never replaced",
                    chunk.identity.part_name
                ),
            ));
        }

        let paths = PartialPaths::new(&runtime, &chunk.identity.part_name);
        let prior = read_state(&paths.state)?;
        let mut offset = prior.as_ref().map(|state| state.offset).unwrap_or(0);
        let mut digest = chunk.digest;
        if let Some(state) = &prior {
            if state.identity != chunk.identity {
                return Err(part_refusal(
                    "part_identity_mismatch",
                    format!(
                        "the partial transfer of {} belongs to a different part identity",
                        chunk.identity.part_name
                    ),
                ));
            }
            if state.digest != chunk.digest || state.total_len != chunk.total_len {
                return Err(part_refusal(
                    "part_source_changed",
                    format!(
                        "the source bytes of {} changed since the transfer started",
                        chunk.identity.part_name
                    ),
                ));
            }
            if offset > state.offset {
                offset = state.offset;
            }
        } else if chunk.digest == 0 && chunk.total_len > 0 {
            return Err(part_refusal(
                "part_digest_mismatch",
                "the sender did not declare a whole-part digest",
            ));
        }

        if chunk.offset != offset {
            return Err(part_refusal(
                "part_transfer_offset",
                format!(
                    "sender resumed at {} but the receiver recorded {offset} for {}",
                    chunk.offset, chunk.identity.part_name
                ),
            ));
        }
        if chunk.offset as usize + chunk.bytes.len() > chunk.total_len as usize {
            return Err(part_refusal(
                "part_truncated",
                format!(
                    "chunk at {} would exceed the declared {} bytes of {}",
                    chunk.offset, chunk.total_len, chunk.identity.part_name
                ),
            ));
        }

        // Write at the recorded offset. Any bytes past the recorded offset from
        // a torn previous write are truncated first.
        let write_paths = paths.clone();
        let write_bytes = chunk.bytes.clone();
        let write_offset = offset;
        let expected_len = chunk.total_len;
        spacestorage_storage::blocking::offload(
            self.seam_log(),
            PART_TRANSFER_WRITE_SITE,
            move || -> Result<(), ColumnarError> {
                write_paths.ensure_parent()?;
                let mut file = std::fs::OpenOptions::new()
                    .create(true)
                    .write(true)
                    .read(true)
                    .open(&write_paths.data)?;
                if write_offset == 0 {
                    file.set_len(0)?;
                } else if file.metadata()?.len() > write_offset {
                    file.set_len(write_offset)?;
                }
                use std::io::{Seek, SeekFrom, Write};
                file.seek(SeekFrom::Start(write_offset))?;
                file.write_all(&write_bytes)?;
                file.sync_all()?;
                let _ = expected_len;
                Ok(())
            },
        )
        .await
        .map_err(|error| ColumnarError::Storage(error.to_string()))??;

        offset += chunk.bytes.len() as u64;
        digest = chunk.digest;
        if !chunk.eof || offset < chunk.total_len {
            let state = PartialState {
                identity: chunk.identity.clone(),
                digest,
                total_len: chunk.total_len,
                offset,
            };
            write_state(&paths.state, &state)?;
            return Ok(PartApply::Partial {
                offset,
                total_len: chunk.total_len,
                digest,
            });
        }

        // The final byte arrived: verify the complete image before publishing.
        let verify_paths = paths.clone();
        let identity = chunk.identity.clone();
        let expected_digest = digest;
        let expected_total = chunk.total_len;
        let expected_blocks = chunk.block_crc32s.clone();
        let domains = domains_for(&info);
        let key_ordinal = info
            .order_by
            .first()
            .and_then(|name| info.columns.iter().find(|column| &column.name == name))
            .map(|column| column.ordinal);
        let verify_identity = identity.clone();
        let verified = spacestorage_storage::blocking::offload(
            self.seam_log(),
            PART_TRANSFER_PUBLISH_SITE,
            move || -> Result<(Vec<u8>, ManifestPart), ColumnarError> {
                let bytes = std::fs::read(&verify_paths.data)?;
                let identity = verify_identity.clone();
                if bytes.len() as u64 != expected_total {
                    return Err(ColumnarError::bad_argument(
                        "part_truncated",
                        format!(
                            "assembled {} bytes but the sender declared {expected_total}",
                            bytes.len()
                        ),
                    ));
                }
                if crc32fast::hash(&bytes) as u64 != expected_digest {
                    return Err(ColumnarError::bad_argument(
                        "part_digest_mismatch",
                        "whole-part digest does not match the sender",
                    ));
                }
                let reader = PartReader::from_bytes(bytes.clone()).map_err(|error| {
                    ColumnarError::bad_argument(
                        "part_footer_crc_mismatch",
                        format!("part footer/header verification failed: {error}"),
                    )
                })?;
                let footer = reader.footer();
                let actual_blocks: Vec<u32> = reader
                    .marks()
                    .iter()
                    .map(|mark| {
                        let from = mark.offset as usize;
                        let to = from.saturating_add(mark.block_len as usize).min(bytes.len());
                        crc32fast::hash(&bytes[from..to])
                    })
                    .collect();
                if actual_blocks != expected_blocks {
                    return Err(ColumnarError::bad_argument(
                        "part_block_crc_mismatch",
                        "one or more block checksums do not match the sender",
                    ));
                }
                // Decode every block: this is the block-level CRC/decompression
                // check the reader performs, before the manifest names the part.
                reader.read_all(&domains, None).map_err(|error| {
                    ColumnarError::bad_argument(
                        "part_block_crc_mismatch",
                        format!("block verification failed: {error}"),
                    )
                })?;
                if reader.header().part_name.as_str() != identity.part_name.as_str()
                    || footer.table_id != identity.table_id
                    || footer.partition_id.as_str() != identity.partition_id.as_str()
                    || footer.level != identity.level
                    || footer.seq != identity.seq
                    || footer.row_count != identity.rows
                    || footer.footer_crc32 != identity.footer_crc32
                {
                    return Err(ColumnarError::bad_argument(
                        "part_identity_mismatch",
                        "part footer disagrees with the declared identity",
                    ));
                }
                let (min_key, max_key) = part_key_bounds(&reader, key_ordinal);
                let entry = ManifestPart {
                    part_name: identity.part_name.clone(),
                    partition_id: identity.partition_id.clone(),
                    level: identity.level,
                    seq: identity.seq,
                    rows: identity.rows,
                    bytes: bytes.len() as u64,
                    min_key,
                    max_key,
                    min_ts: (footer.min_ts != i64::MIN).then_some(footer.min_ts),
                    max_ts: (footer.max_ts != i64::MAX).then_some(footer.max_ts),
                    flushed_lsn: footer.flushed_lsn,
                    footer_crc32: footer.footer_crc32,
                };
                Ok((bytes, entry))
            },
        )
        .await
        .map_err(|error| ColumnarError::Storage(error.to_string()))??;

        // Move the partial into its final immutable path, then publish through
        // the same durable manifest generation the local writer uses.
        let final_path = runtime.dir.join(&identity.part_name);
        let move_from = paths.data.clone();
        let move_to = final_path.clone();
        spacestorage_storage::blocking::offload(
            self.seam_log(),
            PART_TRANSFER_PUBLISH_SITE,
            move || -> Result<(), ColumnarError> {
                if let Some(parent) = move_to.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::rename(&move_from, &move_to)?;
                if let Some(parent) = move_to.parent() {
                    let _ = std::fs::File::open(parent).and_then(|dir| dir.sync_all());
                }
                Ok(())
            },
        )
        .await
        .map_err(|error| ColumnarError::Storage(error.to_string()))??;

        if crate::failpoint::hit(crate::failpoint::site::S22_TRANSFER_AFTER_RENAME_BEFORE_PUBLISH) {
            // The part is at its final immutable path but no manifest names it.
            // The live generation is untouched; boot reaps the orphan.
            return Err(ColumnarError::Cancelled.into());
        }

        let current = runtime.manifest.pin();
        let mut next = (*current).clone();
        next.generation = next.generation.saturating_add(1);
        next.next_part_seq = next.next_part_seq.max(identity.seq.saturating_add(1));
        // A local flush allocates from the guard, not from the manifest. Advance
        // it before the publish so this replica can never mint the same part
        // name again and overwrite the immutable part it just received.
        runtime.guard.advance_part_seq(identity.seq.saturating_add(1));
        next.parts.push(verified.1);
        next.flushed_lsn = next
            .flushed_lsn
            .max(next.parts.iter().map(|part| part.flushed_lsn).max().unwrap_or(0));
        next.sort();
        next.validate_load()?;
        runtime
            .manifest
            .publish_durable(
                runtime.dir.clone(),
                next,
                self.seam_log(),
            )
            .await?;
        let _ = std::fs::remove_file(&paths.state);
        Ok(PartApply::Complete(PartTransferOutcome {
            identity,
            digest,
            published: true,
            already_present: false,
        }))
    }

    fn verify_receiver_identity(
        &self,
        info: &ColumnarTableInfo,
        identity: &PartIdentity,
    ) -> Result<(), ExecError> {
        if info.table_id != identity.table_id {
            // A part's footer binds the table identity (`FR-CH-152`). Replicas
            // of one table share that identity — every replica derives it from
            // the replication group, not from a per-node uuid — so a part that
            // names another table is refused before a byte is written.
            return Err(part_refusal(
                "part_table_mismatch",
                format!(
                    "part {} belongs to table_id {}, receiver table is {}",
                    identity.part_name, identity.table_id, info.table_id
                ),
            ));
        }
        if info.schema_version != identity.schema_version {
            return Err(part_refusal(
                "part_schema_mismatch",
                format!(
                    "part {} is schema_version {}, receiver is {}",
                    identity.part_name, identity.schema_version, info.schema_version
                ),
            ));
        }
        let expected = part_name(&identity.partition_id, identity.level, identity.seq);
        if expected != identity.part_name {
            return Err(part_refusal(
                "part_name_mismatch",
                format!(
                    "part name {} is not `{expected}` for partition {} level {} seq {}",
                    identity.part_name, identity.partition_id, identity.level, identity.seq
                ),
            ));
        }
        Ok(())
    }
}

fn domains_for(info: &ColumnarTableInfo) -> Vec<ValueDomain> {
    let max = info
        .columns
        .iter()
        .map(|column| column.ordinal)
        .max()
        .unwrap_or(0);
    let mut domains = vec![ValueDomain::Utf8; max as usize + 1];
    for column in &info.columns {
        domains[column.ordinal as usize] = column.domain.clone();
    }
    domains
}

fn part_key_bounds(
    reader: &PartReader,
    key_ordinal: Option<u16>,
) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
    let Some(ordinal) = key_ordinal else {
        return (None, None);
    };
    let last = reader.granule_count().saturating_sub(1);
    let min_key = reader
        .summary(0, ordinal)
        .and_then(|summary| summary.min.clone())
        .or_else(|| reader.key_index().entries().first().map(|entry| entry.key.clone()));
    let max_key = reader
        .summary(last, ordinal)
        .and_then(|summary| summary.max.clone());
    (min_key, max_key)
}

/// The durable resume point of an in-flight part transfer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartResumeState {
    pub offset: u64,
    pub total_len: u64,
    pub digest: u64,
}

#[derive(Clone)]
struct PartialPaths {
    data: PathBuf,
    state: PathBuf,
}

impl PartialPaths {
    fn new(runtime: &Arc<TableRuntime>, part: &str) -> Self {
        let incoming = runtime.dir.join("incoming");
        let data = incoming.join(format!("{part}{PARTIAL_SUFFIX}"));
        let state = incoming.join(format!("{part}{PARTIAL_STATE_SUFFIX}"));
        Self { data, state }
    }

    fn ensure_parent(&self) -> Result<(), ColumnarError> {
        if let Some(parent) = self.data.parent() {
            std::fs::create_dir_all(parent)?;
        }
        Ok(())
    }
}

fn read_state(path: &Path) -> Result<Option<PartialState>, ColumnarError> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| ColumnarError::bad_argument("part_transfer_state", error.to_string())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(ColumnarError::Io(error.to_string())),
    }
}

fn write_state(path: &Path, state: &PartialState) -> Result<(), ColumnarError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec(state)
        .map_err(|error| ColumnarError::bad_argument("part_transfer_state", error.to_string()))?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Pull loop
// ---------------------------------------------------------------------------

/// Pull one immutable part from `source` and apply it on `receiver`. A
/// `stop_after_bytes` seam returns [`PartPullResult::Interrupted`] with the
/// durable resume offset; calling again continues from there.
pub async fn pull_part(
    fabric: &PartTransferFabric,
    source: Uuid,
    receiver: &ColumnarEngine,
    namespace: &str,
    database: &str,
    table: &str,
    identity: &PartIdentity,
    options: &PartPullOptions,
) -> Result<PartPullResult, ExecError> {
    let endpoint = fabric.endpoint(source).ok_or_else(|| {
        ColumnarError::refused(
            159,
            "part_transfer_source_down",
            format!("source node {source} has no part-transfer endpoint"),
        )
    })?;
    let mut offset = 0u64;
    let mut expected_digest = 0u64;
    let mut applied = 0u64;
    // Resume from the durable sidecar the receiver recorded for this part. A
    // retried pull after a dropped connection otherwise restarts at 0 and the
    // receiver refuses the offset mismatch (`FR-CH-142`).
    if let Some(resume) = receiver
        .part_resume_state(namespace, database, table, identity)
        .await?
    {
        offset = resume.offset;
        expected_digest = resume.digest;
    }
    loop {
        let request = PartTransferRequest {
            namespace: namespace.to_string(),
            database: database.to_string(),
            table: table.to_string(),
            identity: identity.clone(),
            offset,
            expected_digest,
            max_bytes: options.max_chunk,
        };
        let payload = serde_json::to_vec(&request)
            .map_err(|error| ColumnarError::bad_argument("part_transfer_request", error.to_string()))?;
        let frame = encode_frame(registry::MSG_PART_TRANSFER, &payload);
        let reply = endpoint.transfer_frame(&frame).await?;
        let (reply_frame, used) = decode_frame(&reply).map_err(frame_error)?;
        if used != reply.len() {
            return Err(ColumnarError::bad_argument(
                "internode_frame",
                "trailing bytes after the part-transfer reply",
            )
            .into());
        }
        if reply_frame.msg_type != registry::MSG_PART_TRANSFER_ACK {
            return Err(ColumnarError::bad_argument(
                "internode_frame",
                format!(
                    "message type {} is not a part-transfer reply",
                    reply_frame.msg_type
                ),
            )
            .into());
        }
        let chunk: PartTransferChunk = serde_json::from_slice(&reply_frame.payload)
            .map_err(|error| ColumnarError::bad_argument("part_transfer_chunk", error.to_string()))?;
        let len = chunk.bytes.len() as u64;
        match receiver
            .apply_part_chunk(namespace, database, table, chunk)
            .await?
        {
            PartApply::Complete(outcome) => return Ok(PartPullResult::Complete(outcome)),
            PartApply::Partial {
                offset: next,
                total_len,
                digest,
            } => {
                offset = next;
                expected_digest = digest;
                applied += len;
                if let Some(limit) = options.stop_after_bytes {
                    if applied >= limit && offset < total_len {
                        return Ok(PartPullResult::Interrupted {
                            offset,
                            total_len,
                            digest,
                        });
                    }
                }
            }
        }
    }
}
