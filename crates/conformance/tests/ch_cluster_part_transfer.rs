//! `025` W4 T184 gate: immutable part transfer with integrity binding and
//! resumability (`FR-CH-086/142/152`).
//!
//! Two real `ColumnarEngine` nodes exchange one published part over the
//! dedicated `MSG_PART_TRANSFER` internode frame. The receiver verifies the
//! whole-part digest, the footer CRC, every block CRC and the identity fields
//! before the manifest names the part. A dropped connection resumes from the
//! recorded offset/digest; an aborted transfer leaves no visible part.

#![cfg(feature = "ch-cluster")]

mod support;

use std::path::{Path, PathBuf};

use support::ch_cluster::{assert_ok, exception, rows, ClusterLab};

use spacestorage_columnar::part_transfer::{
    pull_part, PartIdentity, PartPullOptions, PartPullResult, PartTransferChunk,
    PartTransferRequest,
};
use spacestorage_query::relational::LiteralValue;
use uuid::Uuid;

/// The receiver is a real replica of the source table (`T183` group), so a part
/// whose footer binds the **origin** replica's `table_id` is legitimately held
/// here (`FR-CH-152`). A local non-replicated table is the negative control.
async fn source_lab() -> ClusterLab {
    let lab = ClusterLab::boot(2).await;
    for index in 0..lab.nodes.len() {
        assert_ok(
            lab.exec(
                index,
                &format!(
                    "CREATE TABLE events (id UInt64, v Int64) \
                     ENGINE = ReplicatedMergeTree('/lab/events', 'n{index}') ORDER BY id"
                ),
            )
            .await,
        );
    }
    assert_ok(
        lab.exec(
            1,
            "CREATE TABLE plain (id UInt64, v Int64) ENGINE = MergeTree() ORDER BY id",
        )
        .await,
    );
    assert_ok(
        lab.exec(0, "INSERT INTO events (id, v) VALUES (1, 10), (2, 20), (3, 30)")
            .await,
    );
    lab.nodes[0].engine.flush("default", Some("default"), "events").await.unwrap();
    lab
}

async fn only_part(lab: &ClusterLab) -> PartIdentity {
    let parts = lab.parts(0, "default", "events").await;
    assert_eq!(parts.len(), 1, "expected exactly one flushed part: {parts:?}");
    parts[0].clone()
}

async fn source_chunk(
    lab: &ClusterLab,
    identity: &PartIdentity,
    offset: u64,
    max_bytes: u64,
) -> PartTransferChunk {
    let request = PartTransferRequest {
        namespace: "default".into(),
        database: "default".into(),
        table: "events".into(),
        identity: identity.clone(),
        offset,
        expected_digest: 0,
        max_bytes,
    };
    lab.nodes[0]
        .engine
        .serve_part_transfer("default", "default", "events", &request)
        .await
        .unwrap()
}

fn pull_options(max_chunk: u64, stop_after_bytes: Option<u64>) -> PartPullOptions {
    PartPullOptions {
        max_chunk,
        stop_after_bytes,
    }
}

async fn pull(
    lab: &ClusterLab,
    identity: &PartIdentity,
    options: &PartPullOptions,
) -> PartPullResult {
    pull_part(
        &lab.part_fabric,
        lab.nodes[0].id,
        &lab.nodes[1].engine,
        "default",
        "default",
        "events",
        identity,
        options,
    )
    .await
    .unwrap()
}

async fn receiver_ids(lab: &ClusterLab) -> Vec<u64> {
    rows(lab.exec(1, "SELECT id FROM events").await)
        .into_iter()
        .map(|row| match &row[0] {
            LiteralValue::UInt(value) => *value,
            other => panic!("expected a UInt id, got {other:?}"),
        })
        .collect()
}

fn assert_transfer_error(error: spacestorage_query::ExecError, name: &str) {
    let text = format!("{error}");
    assert!(text.contains(name), "expected {name}, got {text}");
}

/// The per-node directory of `events`: the part is stored under the table id,
/// which every replica of the group shares.
fn part_path(lab: &ClusterLab, index: usize, identity: &PartIdentity) -> PathBuf {
    lab.node_dir(index)
        .join("tables")
        .join(identity.table_id.to_string())
        .join(&identity.part_name)
}

fn files_with_suffix(root: &Path, suffix: &str, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            files_with_suffix(&path, suffix, out);
        } else if path.to_string_lossy().ends_with(suffix) {
            out.push(path);
        }
    }
}

/// A full transfer publishes the exact bytes and the receiver serves the rows.
#[tokio::test]
async fn full_transfer_publishes_and_serves_rows() {
    let lab = source_lab().await;
    let identity = only_part(&lab).await;
    let result = pull(&lab, &identity, &pull_options(64, None)).await;
    match result {
        PartPullResult::Complete(outcome) => {
            assert!(outcome.published && !outcome.already_present);
            assert_eq!(outcome.identity, identity);
        }
        other => panic!("expected a complete transfer, got {other:?}"),
    }

    // Replicas of one group share the table identity, so the receiver's
    // published part is the origin identity, unchanged.
    assert_eq!(lab.parts(1, "default", "events").await, vec![identity.clone()]);
    let source = std::fs::read(part_path(&lab, 0, &identity)).unwrap();
    let target = std::fs::read(part_path(&lab, 1, &identity)).unwrap();
    assert_eq!(source, target, "the transferred part is byte-identical");
    let mut ids = receiver_ids(&lab).await;
    ids.sort_unstable();
    assert_eq!(ids, vec![1, 2, 3]);
}

/// A corrupted footer, block or whole-part digest is refused by name and no
/// part becomes visible.
#[tokio::test]
async fn corrupted_footer_block_and_digest_are_refused_before_publish() {
    // Whole-part digest.
    let lab = source_lab().await;
    let identity = only_part(&lab).await;
    let mut chunk = source_chunk(&lab, &identity, 0, 8 * 1024 * 1024).await;
    chunk.digest ^= 0xdead_beef;
    let error = lab.nodes[1]
        .engine
        .apply_part_chunk("default", "default", "events", chunk)
        .await
        .unwrap_err();
    assert_transfer_error(error, "part_digest_mismatch");
    assert!(lab.parts(1, "default", "events").await.is_empty());

    // Corrupted footer: recompute the whole-part digest so only the footer
    // verification can catch it.
    let lab = source_lab().await;
    let identity = only_part(&lab).await;
    let mut chunk = source_chunk(&lab, &identity, 0, 8 * 1024 * 1024).await;
    let last = chunk.bytes.len() - 1;
    chunk.bytes[last] ^= 0xff;
    chunk.digest = crc32fast::hash(&chunk.bytes) as u64;
    let error = lab.nodes[1]
        .engine
        .apply_part_chunk("default", "default", "events", chunk)
        .await
        .unwrap_err();
    assert_transfer_error(error, "part_footer_crc_mismatch");
    assert!(lab.parts(1, "default", "events").await.is_empty());

    // Corrupted block: digest and block list disagree with the bytes. Flip the
    // last byte of the first block's stored payload so the file still parses
    // and only the block CRC can catch it.
    let lab = source_lab().await;
    let identity = only_part(&lab).await;
    let mut chunk = source_chunk(&lab, &identity, 0, 8 * 1024 * 1024).await;
    let reader =
        spacestorage_columnar::part::reader::PartReader::from_bytes(chunk.bytes.clone()).unwrap();
    let first = reader.marks().first().expect("a part has at least one block").clone();
    let at = first.offset as usize + first.block_len as usize - 1;
    chunk.bytes[at] ^= 0x01;
    chunk.digest = crc32fast::hash(&chunk.bytes) as u64;
    let error = lab.nodes[1]
        .engine
        .apply_part_chunk("default", "default", "events", chunk)
        .await
        .unwrap_err();
    assert_transfer_error(error, "part_block_crc_mismatch");
    assert!(lab.parts(1, "default", "events").await.is_empty());
}

/// Wrong table identity, schema version, part name and an unknown source part
/// are each refused by name before any bytes are published.
#[tokio::test]
async fn identity_and_schema_mismatches_are_refused_by_name() {
    let lab = source_lab().await;
    let identity = only_part(&lab).await;

    // A part whose `table_id` is not this table's is refused before any bytes,
    // on a plain table and on a replica alike: replicas of one group share the
    // identity, so a foreign `table_id` is another table's part.
    let mut wrong_table = source_chunk(&lab, &identity, 0, 8 * 1024 * 1024).await;
    wrong_table.identity.table_id = Uuid::now_v7();
    let error = lab.nodes[1]
        .engine
        .apply_part_chunk("default", "default", "plain", wrong_table)
        .await
        .unwrap_err();
    assert_transfer_error(error, "part_table_mismatch");

    let mut wrong_schema = source_chunk(&lab, &identity, 0, 8 * 1024 * 1024).await;
    wrong_schema.identity.schema_version += 1;
    let error = lab.nodes[1]
        .engine
        .apply_part_chunk("default", "default", "events", wrong_schema)
        .await
        .unwrap_err();
    assert_transfer_error(error, "part_schema_mismatch");

    let mut wrong_name = source_chunk(&lab, &identity, 0, 8 * 1024 * 1024).await;
    wrong_name.identity.part_name = "0-999.part".into();
    let error = lab.nodes[1]
        .engine
        .apply_part_chunk("default", "default", "events", wrong_name)
        .await
        .unwrap_err();
    assert_transfer_error(error, "part_name_mismatch");

    // A receiver without the table refuses before any bytes.
    let mut no_table = source_chunk(&lab, &identity, 0, 8 * 1024 * 1024).await;
    no_table.identity.table_id = identity.table_id;
    let error = lab.nodes[1]
        .engine
        .apply_part_chunk("default", "default", "missing", no_table)
        .await
        .unwrap_err();
    assert_transfer_error(error, "unknown_table");

    // The sender refuses an unknown part name before reading bytes.
    let mut unknown = identity.clone();
    unknown.part_name = "0-999.part".into();
    let request = PartTransferRequest {
        namespace: "default".into(),
        database: "default".into(),
        table: "events".into(),
        identity: unknown,
        offset: 0,
        expected_digest: 0,
        max_bytes: 1024,
    };
    let error = lab.nodes[0]
        .engine
        .serve_part_transfer("default", "default", "events", &request)
        .await
        .unwrap_err();
    assert_transfer_error(error, "part_unknown");
    assert!(lab.parts(1, "default", "events").await.is_empty());
}

/// A transfer interrupted after a chunk resumes from the durable offset and
/// yields the byte-identical part; the second transfer is idempotent.
#[tokio::test]
async fn interrupted_transfer_resumes_to_the_identical_part() {
    let lab = source_lab().await;
    let identity = only_part(&lab).await;
    let first = pull(&lab, &identity, &pull_options(32, Some(32))).await;
    let offset = match first {
        PartPullResult::Interrupted { offset, total_len, .. } => {
            assert!(offset < total_len);
            offset
        }
        other => panic!("expected an interruption, got {other:?}"),
    };
    assert!(offset > 0);
    // Nothing is visible while the transfer is partial.
    assert!(lab.parts(1, "default", "events").await.is_empty());

    let second = pull(&lab, &identity, &pull_options(32, None)).await;
    assert!(matches!(second, PartPullResult::Complete(_)), "{second:?}");
    let source = std::fs::read(part_path(&lab, 0, &identity)).unwrap();
    let target = std::fs::read(part_path(&lab, 1, &identity)).unwrap();
    assert_eq!(source, target, "a resumed transfer is byte-identical");

    // A third transfer of the same immutable part publishes nothing.
    let before = lab.parts(1, "default", "events").await;
    let third = pull(&lab, &identity, &pull_options(32, None)).await;
    match third {
        PartPullResult::Complete(outcome) => {
            assert!(outcome.already_present);
            assert!(!outcome.published);
        }
        other => panic!("expected idempotent completion, got {other:?}"),
    }
    assert_eq!(lab.parts(1, "default", "events").await, before);
    assert_eq!(receiver_ids(&lab).await.len(), 3, "no duplicated rows");
}

/// A completed part survives a receiver restart; an aborted transfer leaves no
/// visible part and boot recovery reaps the partial file.
#[tokio::test]
async fn completed_part_survives_restart_and_abort_leaves_no_orphan() {
    // Abort: partial bytes exist on disk but the manifest never names them.
    let mut lab = source_lab().await;
    let identity = only_part(&lab).await;
    let first = pull(&lab, &identity, &pull_options(32, Some(32))).await;
    assert!(matches!(first, PartPullResult::Interrupted { .. }));
    assert!(lab.parts(1, "default", "events").await.is_empty());
    let mut orphans = Vec::new();
    files_with_suffix(lab.node_dir(1), ".part.partial", &mut orphans);
    assert!(!orphans.is_empty(), "the partial file is the resume state");
    lab.restart_node(1).await;
    assert!(
        lab.parts(1, "default", "events").await.is_empty(),
        "boot must not publish a partial transfer"
    );
    let mut leftovers = Vec::new();
    files_with_suffix(lab.node_dir(1), ".part.partial", &mut leftovers);
    assert!(leftovers.is_empty(), "boot reaps the orphan: {leftovers:?}");

    // Complete, then restart the receiver and keep serving the part.
    let second = pull(&lab, &identity, &pull_options(32, None)).await;
    assert!(matches!(second, PartPullResult::Complete(_)), "{second:?}");
    let before = lab.parts(1, "default", "events").await;
    assert_eq!(before, vec![identity.clone()]);
    lab.restart_node(1).await;
    assert_eq!(lab.parts(1, "default", "events").await, before);
    let mut ids = receiver_ids(&lab).await;
    ids.sort_unstable();
    assert_eq!(ids, vec![1, 2, 3]);
}

/// A resumed transfer whose source bytes changed is refused (part immutability).
#[tokio::test]
async fn resume_after_a_source_change_is_refused() {
    // Simulate a source that produced the first chunk and then changed by
    // resuming with an offset and a different expected digest.
    let lab = source_lab().await;
    let identity = only_part(&lab).await;
    let chunk = source_chunk(&lab, &identity, 0, 32).await;
    let changed_digest = chunk.digest ^ 0x1;
    let request = PartTransferRequest {
        namespace: "default".into(),
        database: "default".into(),
        table: "events".into(),
        identity: identity.clone(),
        offset: 32,
        expected_digest: changed_digest,
        max_bytes: 32,
    };
    let error = lab.nodes[0]
        .engine
        .serve_part_transfer("default", "default", "events", &request)
        .await
        .unwrap_err();
    assert_transfer_error(error, "part_source_changed");

    // A receiver that already recorded a different digest also refuses.
    let first = pull(&lab, &identity, &pull_options(32, Some(32))).await;
    assert!(matches!(first, PartPullResult::Interrupted { .. }));
    let mut next = source_chunk(&lab, &identity, 32, 32).await;
    next.digest ^= 0x1;
    let error = lab.nodes[1]
        .engine
        .apply_part_chunk("default", "default", "events", next)
        .await
        .unwrap_err();
    assert_transfer_error(error, "part_source_changed");
    assert!(lab.parts(1, "default", "events").await.is_empty());
}
