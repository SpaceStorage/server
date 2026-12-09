//! `025` W4 T179 gate: a shard insert that stops at a durability seam is never
//! acknowledged (`FR-CH-127`), one seam at a time.
//!
//! The W1 crash seams S1–S4 are process-wide and one-shot, so this file holds a
//! **single** test that walks them in order; no other test in this binary can
//! race the environment. The W1 recovery proof for the durable-but-unacked S4
//! row is `ch_core_durability` (T069); here the distributed coordinator's
//! obligation is that no seam turns into a success or a visible row before
//! recovery.

#![cfg(feature = "ch-cluster")]

mod support;

use support::ch_cluster::{assert_ok, exception, rows, ClusterLab};

use spacestorage_columnar::failpoint::site;

const CREATE_EVENTS: &str =
    "CREATE TABLE events (id UInt64, v Int64) ENGINE = MergeTree() ORDER BY id";
const CREATE_DIST: &str = "CREATE TABLE dist (id UInt64, v Int64) \
     ENGINE = Distributed('lab', 'default', 'events')";
const FAILPOINT: &str = "SPACESTORAGE_TEST_FAILPOINT";

#[tokio::test]
async fn distributed_insert_never_acks_a_shard_that_hit_a_seam() {
    let lab = ClusterLab::boot(1).await;
    lab.create_on_all(CREATE_EVENTS).await;
    assert_ok(lab.exec(0, CREATE_DIST).await);

    // S4 is durable-but-unacked; the other three leave nothing durable. In every
    // case the coordinator must not report success and nothing is visible until
    // W1 recovery replays the WAL.
    let seams = [
        site::S1_APPEND,
        site::S2_PARTIAL_FLUSH,
        site::S3_AFTER_FLUSH_BEFORE_DURABLE,
        site::S4_AFTER_ACK_BEFORE_MEMTABLE,
    ];
    for seam in seams {
        // SAFETY: one test in this binary owns the process-wide variable.
        unsafe { std::env::set_var(FAILPOINT, seam) };
        let before = lab.endpoint(0).writes();
        let refusal = exception(lab.exec(0, "INSERT INTO dist (id, v) VALUES (1, 10)").await);
        unsafe { std::env::remove_var(FAILPOINT) };

        assert_eq!(refusal.code, 159, "{seam}: {refusal:?}");
        assert!(
            refusal.message.contains("insert_quorum_not_met"),
            "{seam}: the coordinator reports the unmet quorum: {:?}",
            refusal.message
        );
        assert_eq!(
            lab.endpoint(0).writes(),
            before + 1,
            "{seam}: the shard actually executed the insert fragment"
        );
        assert!(
            rows(lab.exec(0, "SELECT id FROM events").await).is_empty(),
            "{seam}: no row is visible before recovery"
        );
    }
}
