//! Narrow public **object/bucket-layer facade** for non-S3 dialects (022 R2).
//!
//! WebDAV (`crates/handler-webdav`) reuses the exact S3 primitives through this
//! module so object bodies, ETag, size, `Content-Type`, `Last-Modified`, and
//! user metadata are identical to the S3 view *by construction* — there is one
//! object model and no second object path (constitution Arch. Contracts; FR-020,
//! FR-023). This is a re-export seam, not a new engine.
//!
//! The long-term shape is a neutral `spacestorage-object-layer` crate consumed
//! by both S3 and WebDAV; that extraction is tracked hardening (research R2), not
//! this slice.

// --- object write/read/staging primitives -----------------------------------
pub use crate::dispatch::{
    abort_staged_chunks, abort_staged_chunks_async, apply_query_headers, commit_staged_object,
    commit_staged_object_async, copy_object, copy_object_async, list_keys, list_keys_async,
    list_keys_page, list_keys_page_async,
    put_object_bytes, put_object_with_meta, put_object_with_meta_async, read_staged_chunk,
    read_stored_object, read_stored_object_async, stage_object_chunk, stage_object_chunk_async,
    stored_object_stat, stored_object_stat_async,
};
// --- GET/HEAD modifier + wire checksum validation (022 T052) -----------------
// WebDAV reuses the S3 `Range`/conditional modifier path and `Content-MD5`
// validation so the error cause and status match the `019` S3 path exactly.
pub use crate::checksum::check_headers;
pub use crate::handler::apply_get_modifiers;
// --- the S3 verb dispatcher itself ------------------------------------------
// WebDAV routes object/bucket verbs (`PUTOBJECT`/`GETOBJECT`/`HEADOBJECT`/
// `DELETEOBJECT`/`CREATEBUCKET`/`DELETEBUCKET`) through the *same* S3 dispatch so
// there is exactly one object/bucket code path (022 R2; FR-020/FR-023).
pub use crate::dispatch::dispatch as s3_dispatch;
pub use crate::dispatch::dispatch_async as s3_dispatch_async;
// --- container-options control record (`\0opts`) ----------------------------
pub use crate::dispatch::{read_bucket_opts, store_bucket_opts};
// --- session + reply shapes -------------------------------------------------
pub use crate::dispatch::{ObjectReply, S3Reply, SessionState};
// --- object metadata envelope ----------------------------------------------
pub use crate::etag::{multipart_etag, single_part_etag};
pub use crate::meta::{
    ObjectMeta, http_date, iso8601, load_value, parse_http_date, response_headers, store_value,
};
// --- staged/chunked streaming shape ----------------------------------------
pub use crate::stream::{CHUNK_WINDOW, chunk_object_key, encode_manifest, parse_manifest};

use crate::dispatch::S3Reply as Reply;

/// Convenience wrapper over [`SessionState::object_key_exists`] for dialect code
/// that only holds a `&SessionState` (022 R2).
pub fn object_key_exists(session: &mut SessionState, bucket: &str, key: &str) -> Result<bool, Reply> {
    session.object_key_exists(bucket, key)
}

pub async fn object_key_exists_async(
    session: &mut SessionState,
    bucket: &str,
    key: &str,
) -> Result<bool, Reply> {
    session.object_key_exists_async(bucket, key).await
}

pub fn local_object_key_present(session: &SessionState, bucket: &str, key: &str) -> bool {
    session.local_object_key_present(bucket, key)
}

/// Whether any object key exists under `prefix` without materializing the full
/// matching set (`FR-027`).
pub fn prefix_has_keys(
    session: &SessionState,
    bucket: &str,
    prefix: &str,
) -> Result<bool, Reply> {
    let (page, _) = list_keys_page(session, bucket, prefix, None, 1)?;
    Ok(!page.is_empty())
}

pub async fn prefix_has_keys_async(
    session: &SessionState,
    bucket: &str,
    prefix: &str,
) -> Result<bool, Reply> {
    let (page, _) = list_keys_page_async(session, bucket, prefix, None, 1).await?;
    Ok(!page.is_empty())
}
