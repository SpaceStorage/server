//! `025` T218 gate: part-level backup and restore (`FR-CH-250`,
//! `contracts/part-format.md` §11).
//!
//! A backup is verified before anything is written: the trailer is last, every
//! artifact carries size + CRC32, and the footer manifest names the descriptor.
//! The gate proves:
//!
//! - a real backup of a real table (part + `.sidx` sidecar) restores into a new
//!   table and serves the same rows, including a sidecar-driven prune;
//! - a truncated or bit-flipped backup is a named failure and leaves the target
//!   empty (an unrestorable backup is a failure, never a partial success);
//! - an encrypted table's backup restores with the same key, a node without a
//!   cipher refuses the `CREATE`/read by name, and the **wrong key** fails
//!   closed with `decryption_failed` and returns no plaintext.

#![cfg(all(feature = "ch-surface", unix))]

mod support;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use support::ch;

use spacestorage_columnar::engine::{ColumnarEngine, ColumnarEngineConfig};
use spacestorage_columnar::part::crypto::{AeadPartCipher, SharedPartCipher};
use spacestorage_query::relational::LiteralValue;
use spacestorage_query::ExecError;

const DDL: &str = "CREATE TABLE t (id UInt64, v UInt64) ENGINE = MergeTree() ORDER BY id";
const DST: &str = "CREATE TABLE dst (id UInt64, v UInt64) ENGINE = MergeTree() ORDER BY id";
const ENC_DDL: &str =
    "CREATE TABLE t (id UInt64, v UInt64) ENGINE = MergeTree() ORDER BY id \
     SETTINGS SPACESTORAGE_ENCRYPTED = 1";
const ENC_DST: &str =
    "CREATE TABLE dst (id UInt64, v UInt64) ENGINE = MergeTree() ORDER BY id \
     SETTINGS SPACESTORAGE_ENCRYPTED = 1";

fn cipher(byte: u8) -> SharedPartCipher {
    Arc::new(AeadPartCipher::new([byte; 32], 1))
}

async fn open(root: &Path, cipher: Option<SharedPartCipher>) -> Arc<ColumnarEngine> {
    ColumnarEngine::open(
        root.to_path_buf(),
        ColumnarEngineConfig {
            cipher,
            ..Default::default()
        },
    )
    .await
    .unwrap()
}

async fn create(engine: &Arc<ColumnarEngine>, sql: &str, name: &str) {
    let plan = ch::plan_for(sql, &ch::stub(name), "default", "default").unwrap();
    ch::run(engine, plan).await.unwrap();
}

async fn insert(engine: &Arc<ColumnarEngine>, table: &str, sql: &str) {
    let descriptor = engine
        .catalog()
        .lookup("default", Some("default"), table)
        .unwrap();
    let plan = ch::plan_for(sql, &descriptor, "default", "default").unwrap();
    ch::run(engine, plan).await.unwrap();
}

async fn select(
    engine: &Arc<ColumnarEngine>,
    table: &str,
    sql: &str,
) -> Result<Vec<Vec<LiteralValue>>, ExecError> {
    let descriptor = engine
        .catalog()
        .lookup("default", Some("default"), table)
        .unwrap();
    let plan = ch::plan_for(sql, &descriptor, "default", "default").unwrap();
    ch::run(engine, plan).await.map(|result| ch::result_rows(&result))
}

fn backup_path(root: &Path, name: &str) -> PathBuf {
    root.join(name)
}

fn seeded_rows() -> Vec<Vec<LiteralValue>> {
    vec![
        vec![LiteralValue::UInt(1), LiteralValue::UInt(10)],
        vec![LiteralValue::UInt(2), LiteralValue::UInt(20)],
        vec![LiteralValue::UInt(3), LiteralValue::UInt(30)],
    ]
}

/// A backup of a table with a skip-index sidecar restores every artifact and
/// still answers a sidecar-driven prune.
#[tokio::test]
async fn a_part_plus_sidecar_backup_restores_into_a_new_table_and_prunes() {
    let root = tempfile::tempdir().unwrap();
    let engine = open(root.path(), None).await;
    create(&engine, DDL, "t").await;
    insert(
        &engine,
        "t",
        "CREATE INDEX by_v ON t (v) TYPE minmax GRANULARITY 1",
    )
    .await;
    insert(&engine, "t", "INSERT INTO t VALUES (1, 10), (2, 20), (3, 30)").await;
    engine.flush("default", Some("default"), "t").await.unwrap();

    let backup = backup_path(root.path(), "t.cbak");
    let manifest = engine
        .backup_table("default", Some("default"), "t", backup.clone())
        .await
        .unwrap();
    assert_eq!(manifest.table, "t");
    assert!(
        manifest.artifacts.iter().any(|a| a.name.ends_with(".sidx")),
        "the sidecar is part of the backup: {:?}",
        manifest.artifacts
    );

    create(&engine, DST, "dst").await;
    let restored = engine
        .restore_table("default", Some("default"), "dst", backup)
        .await
        .unwrap();
    assert_eq!(restored.manifest.table_id, manifest.table_id);
    assert_eq!(
        select(&engine, "dst", "SELECT id, v FROM dst ORDER BY id")
            .await
            .unwrap(),
        seeded_rows()
    );
    // The restored minmax sidecar is read, not ignored: a prune still returns
    // exactly the matching row.
    assert_eq!(
        select(&engine, "dst", "SELECT id FROM dst WHERE v = 20")
            .await
            .unwrap(),
        vec![vec![LiteralValue::UInt(2)]]
    );
}

/// A truncated or corrupted backup is refused by name and writes nothing.
#[tokio::test]
async fn a_truncated_or_corrupt_backup_is_refused_and_leaves_no_partial_table() {
    let root = tempfile::tempdir().unwrap();
    let engine = open(root.path(), None).await;
    create(&engine, DDL, "t").await;
    insert(&engine, "t", "INSERT INTO t VALUES (1, 10), (2, 20)").await;
    engine.flush("default", Some("default"), "t").await.unwrap();
    let backup = backup_path(root.path(), "t.cbak");
    engine
        .backup_table("default", Some("default"), "t", backup.clone())
        .await
        .unwrap();

    create(&engine, DST, "dst").await;
    let bytes = std::fs::read(&backup).unwrap();

    // Truncated: the trailer is gone.
    let truncated = backup_path(root.path(), "truncated.cbak");
    std::fs::write(&truncated, &bytes[..bytes.len() / 2]).unwrap();
    let error = engine
        .restore_table("default", Some("default"), "dst", truncated)
        .await
        .unwrap_err();
    assert!(
        format!("{error}").contains("backup_truncated"),
        "named truncation refusal: {error}"
    );
    assert!(
        select(&engine, "dst", "SELECT id FROM dst").await.unwrap().is_empty(),
        "a failed restore publishes no rows"
    );

    // Bit flip inside the body: checksum failure.
    let corrupt = backup_path(root.path(), "corrupt.cbak");
    let mut flipped = bytes.clone();
    flipped[20] ^= 0xff;
    std::fs::write(&corrupt, flipped).unwrap();
    let error = engine
        .restore_table("default", Some("default"), "dst", corrupt)
        .await
        .unwrap_err();
    assert!(
        format!("{error}").contains("backup_corrupt"),
        "named corruption refusal: {error}"
    );
    assert!(
        select(&engine, "dst", "SELECT id FROM dst").await.unwrap().is_empty(),
        "a corrupt backup publishes no rows"
    );
}

/// An encrypted backup restores with the same key. A node with no cipher refuses
/// the definition, and the wrong key fails closed with no plaintext.
#[tokio::test]
async fn an_encrypted_backup_restores_with_its_key_and_the_wrong_key_fails_closed() {
    let root = tempfile::tempdir().unwrap();
    let key = cipher(1);
    let engine = open(root.path(), Some(Arc::clone(&key))).await;
    create(&engine, ENC_DDL, "t").await;
    insert(&engine, "t", "INSERT INTO t VALUES (1, 10), (2, 20), (3, 30)").await;
    engine.flush("default", Some("default"), "t").await.unwrap();
    let backup = backup_path(root.path(), "enc.cbak");
    engine
        .backup_table("default", Some("default"), "t", backup.clone())
        .await
        .unwrap();

    // Restore into a second encrypted table on the same node/key.
    create(&engine, ENC_DST, "dst").await;
    engine
        .restore_table("default", Some("default"), "dst", backup.clone())
        .await
        .unwrap();
    assert_eq!(
        select(&engine, "dst", "SELECT id, v FROM dst ORDER BY id")
            .await
            .unwrap(),
        seeded_rows()
    );

    // A node with no cipher cannot declare an encrypted table.
    drop(engine);
    let bare = open(root.path(), None).await;
    let fresh = "CREATE TABLE t2 (id UInt64, v UInt64) ENGINE = MergeTree() ORDER BY id \
                 SETTINGS SPACESTORAGE_ENCRYPTED = 1";
    let plan = ch::plan_for(fresh, &ch::stub("t2"), "default", "default").unwrap();
    let outcome = ch::run(&bare, plan).await.unwrap_err();
    assert!(
        format!("{outcome}").contains("clickhouse_code=48"),
        "no-cipher node refuses CREATE: {outcome}"
    );
    // ... and reading the existing encrypted table without a key is a named
    // refusal, never plaintext.
    let error = select(&bare, "dst", "SELECT id, v FROM dst").await.unwrap_err();
    assert!(
        format!("{error}").contains("decryption_unavailable"),
        "no-key read refuses by name: {error}"
    );
    drop(bare);

    // The wrong key at the same version fails the AEAD tag.
    let wrong = open(root.path(), Some(cipher(2))).await;
    let error = select(&wrong, "dst", "SELECT id, v FROM dst")
        .await
        .unwrap_err();
    let text = format!("{error}");
    assert!(
        text.contains("decryption_failed"),
        "wrong key is a decryption failure: {text}"
    );
    drop(wrong);

    // The correct key still reads: a failed attempt never rotated the part.
    let again = open(root.path(), Some(key)).await;
    assert_eq!(
        select(&again, "dst", "SELECT id, v FROM dst ORDER BY id")
            .await
            .unwrap(),
        seeded_rows()
    );
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_files(&path, out);
        } else {
            out.push(path);
        }
    }
}

fn table_files(engine: &Arc<ColumnarEngine>, root: &Path, table: &str) -> Vec<PathBuf> {
    let descriptor = engine
        .catalog()
        .lookup("default", Some("default"), table)
        .unwrap();
    let mut files = Vec::new();
    collect_files(
        &root.join("tables").join(descriptor.table_id.to_string()),
        &mut files,
    );
    files
}

/// `T219`: an encrypted table's sealed units hold ciphertext on disk — the
/// `SSB1` block payload and the `.sidx` sidecar. The scan is proven sensitive on
/// an unencrypted twin, so a green result is not a vacuous pass.
///
/// The part's navigation metadata is a different unit: `contracts/part-format.md`
/// §11 seals blocks only and W7 takes no format bump, so per-granule min/max
/// summaries and the sorting-key index stay cleartext. That boundary is pinned
/// below and recorded in the ledger, instead of being claimed as sealed.
#[tokio::test]
async fn an_encrypted_part_seals_the_block_payload_and_the_sidecar() {
    const MARKER: &str = "SECRET-PLAINTEXT-MARKER-7f3a";
    let root = tempfile::tempdir().unwrap();
    let engine = open(root.path(), Some(cipher(9))).await;
    for (table, encrypted) in [("enc", true), ("plain", false)] {
        let settings = if encrypted {
            " SETTINGS SPACESTORAGE_ENCRYPTED = 1"
        } else {
            ""
        };
        create(
            &engine,
            &format!(
                "CREATE TABLE {table} (id UInt64, s String) ENGINE = MergeTree() ORDER BY id{settings}"
            ),
            table,
        )
        .await;
        insert(
            &engine,
            table,
            &format!("CREATE INDEX by_s ON {table} (s) TYPE minmax GRANULARITY 1"),
        )
        .await;
        insert(
            &engine,
            table,
            &format!("INSERT INTO {table} VALUES (1, '{MARKER}')"),
        )
        .await;
        engine
            .flush("default", Some("default"), table)
            .await
            .unwrap();
    }

    let enc_files = table_files(&engine, root.path(), "enc");
    let enc_part = enc_files
        .iter()
        .find(|path| path.extension().is_some_and(|ext| ext == "part"))
        .unwrap_or_else(|| panic!("no encrypted part to inspect: {enc_files:?}"));
    let enc_sidecar = enc_files
        .iter()
        .find(|path| path.extension().is_some_and(|ext| ext == "sidx"))
        .unwrap_or_else(|| panic!("no encrypted sidecar to inspect: {enc_files:?}"));

    // The sealed block region (between the first block and the granule index)
    // carries no row bytes.
    let bytes = std::fs::read(enc_part).unwrap();
    let reader = spacestorage_columnar::part::reader::PartReader::open(enc_part).unwrap();
    let footer = reader.footer();
    let blocks = &bytes[footer.blocks_offset as usize..footer.granules_offset as usize];
    assert!(
        !blocks
            .windows(MARKER.len())
            .any(|window| window == MARKER.as_bytes()),
        "the sealed block payload carries plaintext row bytes"
    );
    assert!(
        !std::fs::read(enc_sidecar)
            .unwrap()
            .windows(MARKER.len())
            .any(|window| window == MARKER.as_bytes()),
        "the sealed sidecar carries plaintext: {}",
        enc_sidecar.display()
    );
    let summaries_offset = footer.summaries_offset as usize;

    // Positive control: the same scan finds the marker in the plain block region.
    let plain_files = table_files(&engine, root.path(), "plain");
    let plain_part = plain_files
        .iter()
        .find(|path| path.extension().is_some_and(|ext| ext == "part"))
        .unwrap_or_else(|| panic!("no plain part to inspect: {plain_files:?}"));
    let plain = std::fs::read(plain_part).unwrap();
    let plain_reader = spacestorage_columnar::part::reader::PartReader::open(plain_part).unwrap();
    let plain_footer = plain_reader.footer();
    assert!(
        plain[plain_footer.blocks_offset as usize..plain_footer.granules_offset as usize]
            .windows(MARKER.len())
            .any(|window| window == MARKER.as_bytes()),
        "the plaintext scan is not sensitive: {}",
        plain_part.display()
    );

    // Pinned boundary: the cleartext summary section is where the value survives.
    // If a later wave seals the metadata too, this assertion flips and the
    // ledger residual must be withdrawn in the same change.
    let footer_len = u32::from_le_bytes(bytes[bytes.len() - 4..].try_into().unwrap()) as usize;
    let footer_start = bytes.len() - footer_len;
    let summaries = &bytes[summaries_offset..footer_start];
    assert!(
        summaries
            .windows(MARKER.len())
            .any(|window| window == MARKER.as_bytes()),
        "the metadata sections unexpectedly became opaque; update the ledger residual"
    );
}
