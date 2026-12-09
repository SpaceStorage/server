//! `025` T217 gate: cross-version upgrade refusal (`FR-CH-253`, `NFR-CH-014`).
//!
//! Every durable artifact carries a format version. When a build opens a root
//! written by a *newer* product version it must refuse **by name**, not treat the
//! bytes as damage: quarantining a part drops acknowledged rows and falling back
//! to the WAL republishes an older generation over a layout this build does not
//! understand. A version *below* the supported range stays a torn/corrupt
//! artifact and keeps the quarantine-and-repair path.
//!
//! The gate patches real artifacts written by the real engine (part header, part
//! footer, part format, manifest, drive WAL record, skip-index sidecar and a
//! projection part), recomputing every CRC so each patched file is a *valid*
//! artifact declaring a future version, then reopens the same root:
//!
//! - a future version is `ColumnarError::FutureVersion` (`48`,
//!   `incompatible_format_version`) naming the artifact and `found`/`supported`;
//! - a tampered lower version is `Quarantine { reason: BadVersion }` and boot
//!   still opens the table;
//! - untouched artifacts of the current version still open and serve rows.

#![cfg(all(feature = "ch-surface", unix))]

mod support;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use support::ch;

use spacestorage_columnar::engine::{ColumnarEngine, ColumnarEngineConfig};
use spacestorage_columnar::error::ColumnarError;
use spacestorage_columnar::index::skip::SKIP_INDEX_VERSION;
use spacestorage_columnar::manifest::MANIFEST_VERSION;
use spacestorage_columnar::part::footer::{FOOTER_VERSION, FORMAT_VERSION};
use spacestorage_columnar::wal::CCP1_VERSION;
use spacestorage_query::relational::LiteralValue;

const TABLE: &str = "t";
const DDL: &str = "CREATE TABLE t (id UInt64, v UInt64) ENGINE = MergeTree() ORDER BY id";

// -- harness ----------------------------------------------------------------

async fn open(root: &Path) -> Result<Arc<ColumnarEngine>, ColumnarError> {
    ColumnarEngine::open(root.to_path_buf(), ColumnarEngineConfig::default()).await
}

fn live(engine: &Arc<ColumnarEngine>, table: &str) -> spacestorage_query::columnar_ir::ColumnarTableInfo {
    engine
        .catalog()
        .lookup("default", Some("default"), table)
        .unwrap()
}

async fn create(engine: &Arc<ColumnarEngine>, sql: &str, name: &str) {
    let plan = ch::plan_for(sql, &ch::stub(name), "default", "default").unwrap();
    ch::run(engine, plan).await.unwrap();
}

async fn insert(engine: &Arc<ColumnarEngine>, table: &str, sql: &str) {
    let descriptor = live(engine, table);
    let plan = ch::plan_for(sql, &descriptor, "default", "default").unwrap();
    ch::run(engine, plan).await.unwrap();
}

async fn select(engine: &Arc<ColumnarEngine>, table: &str, sql: &str) -> Vec<Vec<LiteralValue>> {
    let descriptor = live(engine, table);
    let plan = ch::plan_for(sql, &descriptor, "default", "default").unwrap();
    let result = ch::run(engine, plan).await.unwrap();
    ch::result_rows(&result)
}

fn table_dir(root: &Path, engine: &Arc<ColumnarEngine>, table: &str) -> PathBuf {
    root.join("tables").join(live(engine, table).table_id.to_string())
}

fn files_ending_with(dir: &Path, suffix: &str) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(suffix))
        })
        .collect();
    paths.sort();
    paths
}

/// Create the table, acknowledge three rows into one real part, and return the
/// engine plus its table directory. The engine is still open when this returns.
async fn seeded(root: &Path) -> (Arc<ColumnarEngine>, PathBuf) {
    let engine = open(root).await.unwrap();
    create(&engine, DDL, TABLE).await;
    insert(&engine, TABLE, "INSERT INTO t VALUES (1, 10), (2, 20), (3, 30)").await;
    engine.flush("default", Some("default"), TABLE).await.unwrap();
    let dir = table_dir(root, &engine, TABLE);
    (engine, dir)
}

/// One future-version refusal: the exact artifact, `found` and `supported`, the
/// ClickHouse code `48` and the stable name.
fn assert_future_version(
    error: &ColumnarError,
    artifact_needle: &str,
    found: u16,
    supported: u16,
) {
    match error {
        ColumnarError::FutureVersion {
            artifact,
            found: recorded_found,
            supported: recorded_supported,
        } => {
            assert_eq!(*recorded_found, found, "{error}");
            assert_eq!(*recorded_supported, supported, "{error}");
            assert!(
                artifact.contains(artifact_needle),
                "the refusal names {artifact_needle:?}: {artifact:?}"
            );
        }
        other => panic!("expected a future-version refusal, got {other:?}"),
    }
    assert_eq!(error.code(), 48, "{error}");
    assert_eq!(error.name(), "incompatible_format_version", "{error}");
    assert!(error.is_future_version(), "{error}");
}

async fn open_refusal(root: &Path, artifact: &str, found: u16, supported: u16) {
    match open(root).await {
        Ok(_) => panic!("a future-{artifact} root must not open"),
        Err(error) => assert_future_version(&error, artifact, found, supported),
    }
}

// -- artifact patchers ------------------------------------------------------

fn patch_u16(path: &Path, offset: usize, value: u16) {
    let mut bytes = std::fs::read(path).unwrap();
    bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    std::fs::write(path, &bytes).unwrap();
}

/// Rewrite a part footer field (`+4` footer version, `+6` part format version)
/// and reseal the footer CRC: the patched part is valid, only its version moved.
fn patch_part_footer(path: &Path, offset: usize, value: u16) {
    let mut bytes = std::fs::read(path).unwrap();
    let len = bytes.len();
    let footer_len = u32::from_le_bytes(bytes[len - 4..].try_into().unwrap()) as usize;
    let footer_start = len - footer_len;
    assert_eq!(&bytes[footer_start..footer_start + 4], b"CLF1");
    assert_eq!(&bytes[0..4], b"CLP1", "the header magic");
    bytes[footer_start + offset..footer_start + offset + 2]
        .copy_from_slice(&value.to_le_bytes());
    let crc = crc32fast::hash(&bytes[footer_start..len - 8]);
    bytes[len - 8..len - 4].copy_from_slice(&crc.to_le_bytes());
    std::fs::write(path, &bytes).unwrap();
}

fn patch_manifest_version(dir: &Path, value: u16) {
    let path = dir.join("manifest");
    let mut bytes = std::fs::read(&path).unwrap();
    assert_eq!(&bytes[..4], b"CLM1");
    bytes[4..6].copy_from_slice(&value.to_le_bytes());
    let len = bytes.len();
    let crc = crc32fast::hash(&bytes[..len - 4]);
    bytes[len - 4..].copy_from_slice(&crc.to_le_bytes());
    std::fs::write(&path, &bytes).unwrap();
}

/// The first `CCP1` record inside a WAL segment, validated by its own CRC.
fn find_ccp1(bytes: &[u8]) -> Option<usize> {
    for start in 0..bytes.len().saturating_sub(56) {
        if &bytes[start..start + 4] != b"CCP1" {
            continue;
        }
        let body_len =
            u32::from_le_bytes(bytes[start + 48..start + 52].try_into().unwrap()) as usize;
        let record_len = 52 + body_len + 4;
        if start + record_len > bytes.len() {
            continue;
        }
        let stored = u32::from_le_bytes(
            bytes[start + record_len - 4..start + record_len]
                .try_into()
                .unwrap(),
        );
        if crc32fast::hash(&bytes[start..start + record_len - 4]) == stored {
            return Some(start);
        }
    }
    None
}

/// Rewrite the first `CCP1` record of the drive WAL to declare a future version.
///
/// The drive frame and the record both carry a CRC over the payload, so both are
/// recomputed: the segment stays a valid WAL holding one record written by a
/// newer build. The frame layout is asserted, so a format change fails here.
fn patch_first_wal_record(root: &Path, version: u16) {
    let wal_dir = root.join("wal");
    let mut segments: Vec<PathBuf> = std::fs::read_dir(&wal_dir)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "wal"))
        .collect();
    segments.sort();
    for segment in segments {
        let mut bytes = std::fs::read(&segment).unwrap();
        let Some(start) = find_ccp1(&bytes) else {
            continue;
        };
        let body_len =
            u32::from_le_bytes(bytes[start + 48..start + 52].try_into().unwrap()) as usize;
        let record_len = 52 + body_len + 4;

        // The CCP1 record itself: version at +4, CRC over everything before it.
        bytes[start + 4..start + 6].copy_from_slice(&version.to_le_bytes());
        let crc = crc32fast::hash(&bytes[start..start + record_len - 4]);
        bytes[start + record_len - 4..start + record_len].copy_from_slice(&crc.to_le_bytes());

        // The enclosing drive frame: `length | crc | format_major | type | lsn |
        // uuid | stamp | payload_len | payload`.
        let frame_start = start
            .checked_sub(47)
            .expect("a CCP1 payload follows its drive frame header");
        let frame_len =
            u32::from_le_bytes(bytes[frame_start..frame_start + 4].try_into().unwrap()) as usize;
        assert_eq!(frame_len, 43 + record_len, "drive frame length covers the record");
        let body_end = frame_start + 4 + frame_len;
        assert_eq!(body_end, start + record_len, "the drive frame ends at the record end");
        let frame_crc = crc32fast::hash(&bytes[frame_start + 8..body_end]);
        bytes[frame_start + 4..frame_start + 8].copy_from_slice(&frame_crc.to_le_bytes());

        std::fs::write(&segment, &bytes).unwrap();
        return;
    }
    panic!("no CCP1 record under {}", wal_dir.display());
}

// -- cases ------------------------------------------------------------------

/// A future part header is refused before the footer is read at all.
#[tokio::test]
async fn a_future_part_header_is_refused_by_name() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let (engine, dir) = seeded(&root).await;
    drop(engine);

    let parts = files_ending_with(&dir, ".part");
    assert_eq!(parts.len(), 1, "one live part: {parts:?}");
    patch_u16(&parts[0], 4, FORMAT_VERSION + 1);

    open_refusal(&root, "part header", FORMAT_VERSION + 1, FORMAT_VERSION).await;
}

/// A future footer version is refused: the bytes after the version field have an
/// unknown layout, so no part of the footer is reinterpreted.
#[tokio::test]
async fn a_future_part_footer_version_is_refused_by_name() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let (engine, dir) = seeded(&root).await;
    drop(engine);

    let parts = files_ending_with(&dir, ".part");
    patch_part_footer(&parts[0], 4, FOOTER_VERSION + 1);

    open_refusal(&root, "footer", FOOTER_VERSION + 1, FOOTER_VERSION).await;
}

/// A future part-format version (a readable footer, an unknown column layout) is
/// refused by name too.
#[tokio::test]
async fn a_future_part_format_version_is_refused_by_name() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let (engine, dir) = seeded(&root).await;
    drop(engine);

    let parts = files_ending_with(&dir, ".part");
    patch_part_footer(&parts[0], 6, FORMAT_VERSION + 1);

    open_refusal(&root, "part", FORMAT_VERSION + 1, FORMAT_VERSION).await;
}

/// A future manifest is refused, and it is **not** rebuilt from the WAL: boot
/// must not republish an older generation over a manifest it cannot read.
#[tokio::test]
async fn a_future_manifest_is_refused_and_not_rebuilt_from_the_wal() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let (engine, dir) = seeded(&root).await;
    drop(engine);

    patch_manifest_version(&dir, MANIFEST_VERSION + 1);
    open_refusal(&root, "manifest", MANIFEST_VERSION + 1, MANIFEST_VERSION).await;

    // A silent WAL fallback would have quarantined the file and written a new
    // generation. The tampered manifest is still exactly where the operator left
    // it, so a downgrade decision stays a manual one.
    let manifest = std::fs::read(dir.join("manifest")).unwrap();
    assert_eq!(
        u16::from_le_bytes(manifest[4..6].try_into().unwrap()),
        MANIFEST_VERSION + 1,
        "the future manifest was not rewritten"
    );
    assert!(
        !dir.join("manifest.tmp").exists(),
        "no replacement manifest was written"
    );
}

/// A WAL record written by a newer build is refused instead of skipped: skipping
/// it would silently drop an acknowledged write.
#[tokio::test]
async fn a_future_wal_record_is_refused_by_name() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let (engine, dir) = seeded(&root).await;
    let table_id = live(&engine, TABLE).table_id.to_string();
    drop(engine);

    patch_first_wal_record(&root, CCP1_VERSION + 1);
    open_refusal(&root, &table_id, CCP1_VERSION + 1, CCP1_VERSION).await;
}

/// A future skip-index sidecar is refused at boot instead of being downgraded to
/// "no index data": the sidecar is a durable artifact with its own version.
#[tokio::test]
async fn a_future_skip_index_sidecar_is_refused_by_name() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let (engine, dir) = seeded(&root).await;
    insert(&engine, TABLE, "INSERT INTO t VALUES (4, 40)").await;
    engine.flush("default", Some("default"), TABLE).await.unwrap();
    {
        let descriptor = live(&engine, TABLE);
        let plan = ch::plan_for(
            "CREATE INDEX by_id ON t (id) TYPE minmax GRANULARITY 1",
            &descriptor,
            "default",
            "default",
        )
        .unwrap();
        ch::run(&engine, plan).await.unwrap();
    }
    let sidecars = files_ending_with(&dir, ".sidx");
    assert!(!sidecars.is_empty(), "the declared index built a sidecar");
    drop(engine);

    patch_u16(&sidecars[0], 4, SKIP_INDEX_VERSION + 1);
    open_refusal(&root, "sidecar", SKIP_INDEX_VERSION + 1, SKIP_INDEX_VERSION).await;
}

/// A projection part written by a newer build is refused by the statement that
/// would read it, instead of silently falling back to the base part.
#[tokio::test]
async fn a_future_projection_part_refuses_the_statement_that_would_read_it() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let engine = open(&root).await.unwrap();
    create(
        &engine,
        "CREATE TABLE t (id UInt64, v UInt64) ENGINE = MergeTree() ORDER BY id \
         PROJECTION by_id (SELECT id ORDER BY id) SETTINGS index_granularity = 1",
        TABLE,
    )
    .await;
    insert(&engine, TABLE, "INSERT INTO t VALUES (1, 10), (2, 20), (3, 30)").await;
    engine.flush("default", Some("default"), TABLE).await.unwrap();
    {
        let descriptor = live(&engine, TABLE);
        let plan = ch::plan_for(
            "ALTER TABLE t MATERIALIZE PROJECTION by_id",
            &descriptor,
            "default",
            "default",
        )
        .unwrap();
        ch::run(&engine, plan).await.unwrap();
    }
    let dir = table_dir(&root, &engine, TABLE);
    let projections = files_ending_with(&dir, ".proj");
    assert_eq!(projections.len(), 1, "one materialized projection: {projections:?}");
    drop(engine);

    patch_u16(&projections[0], 4, FORMAT_VERSION + 1);

    // Boot does not read projection parts (they are found by name next to a live
    // base part), so the root opens; the statement that costs the projection is
    // the refusal, not a silent read of the base part.
    let engine = open(&root).await.unwrap();
    let descriptor = live(&engine, TABLE);
    let plan = ch::plan_for(
        "SELECT id FROM t WHERE id >= 2 ORDER BY id",
        &descriptor,
        "default",
        "default",
    )
    .unwrap();
    let error = ch::run(&engine, plan).await.unwrap_err();
    let message = format!("{error}");
    assert!(
        message.contains("clickhouse_code=48"),
        "a future projection part is a 48: {message}"
    );
    assert!(
        message.contains("name=incompatible_format_version"),
        "the refusal keeps its stable name: {message}"
    );
    assert!(
        message.contains("part header") && message.contains(&(FORMAT_VERSION + 1).to_string()),
        "the refusal names the artifact and the found version: {message}"
    );
}

/// The control case: an untouched root of the current version still opens and
/// serves every acknowledged row exactly once.
#[tokio::test]
async fn the_supported_version_still_opens_and_serves_rows() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let (engine, _dir) = seeded(&root).await;
    drop(engine);

    let engine = open(&root).await.unwrap();
    let rows = select(&engine, TABLE, "SELECT id FROM t ORDER BY id").await;
    assert_eq!(
        rows,
        vec![
            vec![LiteralValue::UInt(1)],
            vec![LiteralValue::UInt(2)],
            vec![LiteralValue::UInt(3)],
        ],
        "every acknowledged row survives a clean restart"
    );
}

/// A tampered version *below* the supported range is damage, not an upgrade: the
/// part is quarantined and the table still opens. This is the deliberate
/// difference from [`a_future_part_header_is_refused_by_name`].
#[tokio::test]
async fn a_tampered_lower_part_version_keeps_the_quarantine_path() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let (engine, dir) = seeded(&root).await;
    drop(engine);

    let parts = files_ending_with(&dir, ".part");
    let name = parts[0].file_name().unwrap().to_string_lossy().into_owned();
    patch_u16(&parts[0], 4, 0);

    let engine = open(&root).await.unwrap_or_else(|error| {
        panic!("a corrupt (not future) part must not refuse the table: {error}")
    });
    assert!(
        dir.join("quarantine").exists(),
        "the corrupt part was moved aside, not read"
    );
    assert!(
        !dir.join(&name).exists(),
        "the quarantined part is no longer live: {name}"
    );
    // The table itself is served (its manifest no longer lists the bad part).
    let descriptor = live(&engine, TABLE);
    let plan = ch::plan_for("SELECT id FROM t", &descriptor, "default", "default").unwrap();
    ch::run(&engine, plan).await.unwrap();
}
