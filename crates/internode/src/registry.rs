//! Message type registry; unknown → Ack unknown_message.

pub const MSG_HEARTBEAT: u16 = 1;
pub const MSG_ACK: u16 = 2;
pub const MSG_FANOUT_WRITE: u16 = 3;
pub const MSG_FANOUT_READ: u16 = 4;
pub const MSG_FORWARD_WRITE: u16 = 5;
pub const MSG_JOIN_REQUEST: u16 = 10;
pub const MSG_JOIN_ACK: u16 = 11;
pub const MSG_PENDING_ANNOUNCE: u16 = 12;
pub const MSG_FENCE_INCARNATION: u16 = 13;
pub const MSG_SECRET_ROTATE: u16 = 14;
/// Raft RequestVote (006).
pub const MSG_RAFT_VOTE: u16 = 20;
/// Raft AppendEntries (006).
pub const MSG_RAFT_APPEND: u16 = 21;
/// Raft InstallSnapshot (006).
pub const MSG_RAFT_SNAPSHOT: u16 = 22;
/// Metadata write forward to leader (006).
pub const MSG_RAFT_FORWARD: u16 = 23;
/// Shared-datatype metrics push to namespace primary (006).
pub const MSG_METRICS_PUSH: u16 = 24;
/// Best-effort quota usage delta (007).
pub const MSG_QUOTA_DELTA: u16 = 25;
/// Shuffle offer (005).
pub const MSG_SHUFFLE_OFFER: u16 = 30;
/// Shuffle push (005).
pub const MSG_SHUFFLE_PUSH: u16 = 31;
/// Shuffle pull (005).
pub const MSG_SHUFFLE_PULL: u16 = 32;
/// Stage abort (005).
pub const MSG_STAGE_ABORT: u16 = 33;
/// Job status notify (005).
pub const MSG_JOB_STATUS: u16 = 34;
/// One federated search query to a SpaceStorage peer (023 Increment 11;
/// `FR-OS-1505`). The payload is `{index, body}` and the reply is
/// `{ok, response}` or `{ok:false, error}`.
pub const MSG_SEARCH_QUERY: u16 = 40;
/// One `025` W4 distributed shard fragment (`FR-CH-034/126`). The payload is an
/// encoded `spacestorage_columnar::distributed::DistributedReadRequest`; the
/// reply is an encoded `DistributedShardResponse` in an `MSG_ACK` frame.
pub const MSG_DISTRIBUTED_FRAGMENT: u16 = 41;
/// `025` W4 `FR-CH-129`: cancel one in-flight distributed fragment. The payload
/// is `{query_id}`; the shard cancels the registered token and stops the work.
pub const MSG_DISTRIBUTED_CANCEL: u16 = 42;
/// `025` W4 `FR-CH-086/142/152`: one immutable-part transfer request/resume.
/// The payload is an encoded
/// `spacestorage_columnar::part_transfer::PartTransferRequest`; the reply is an
/// encoded `PartTransferChunk` in an `MSG_ACK` frame.
pub const MSG_PART_TRANSFER: u16 = 43;
/// `025` W4 `FR-CH-142`: acknowledge/refuse one part-transfer chunk. Reserved so
/// a resumable transfer has its own reply type instead of overloading a
/// distributed-fragment ack.
pub const MSG_PART_TRANSFER_ACK: u16 = 44;
/// `025` W4 `FR-CH-020/135`: one `ON CLUSTER` DDL fragment. The payload is an
/// encoded `spacestorage_query::distributed::DistributedDdlRequest`; the reply
/// is an encoded `DistributedDdlResponse` in an `MSG_ACK` frame.
pub const MSG_DISTRIBUTED_DDL: u16 = 45;

pub fn is_known(msg_type: u16) -> bool {
    matches!(
        msg_type,
        MSG_HEARTBEAT
            | MSG_ACK
            | MSG_FANOUT_WRITE
            | MSG_FANOUT_READ
            | MSG_FORWARD_WRITE
            | MSG_JOIN_REQUEST
            | MSG_JOIN_ACK
            | MSG_PENDING_ANNOUNCE
            | MSG_FENCE_INCARNATION
            | MSG_SECRET_ROTATE
            | MSG_RAFT_VOTE
            | MSG_RAFT_APPEND
            | MSG_RAFT_SNAPSHOT
            | MSG_RAFT_FORWARD
            | MSG_METRICS_PUSH
            | MSG_QUOTA_DELTA
            | MSG_SHUFFLE_OFFER
            | MSG_SHUFFLE_PUSH
            | MSG_SHUFFLE_PULL
            | MSG_STAGE_ABORT
            | MSG_JOB_STATUS
            | MSG_SEARCH_QUERY
            | MSG_DISTRIBUTED_FRAGMENT
            | MSG_DISTRIBUTED_CANCEL
            | MSG_PART_TRANSFER
            | MSG_PART_TRANSFER_ACK
            | MSG_DISTRIBUTED_DDL
    )
}

pub fn unknown_ack_payload() -> &'static [u8] {
    br#"{"error":"unknown_message"}"#
}
