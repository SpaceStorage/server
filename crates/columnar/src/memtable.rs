//! Bounded per-table memtable (`contracts/manifest-and-recovery.md` §3.1, §5).
//!
//! A block is admitted **before** the WAL append, so a block that cannot fit is
//! refused `241` while nothing durable has been written (S0). The table state
//! machine is `Accumulating → Flushing → Accumulating`; a flush drains only
//! blocks at or below its target `lsn`, and `flushed_lsn` never decreases.
//!
//! The memtable lock is synchronous (`parking_lot`) and is never held across an
//! `.await`; [`TableWriteGuard`] exists to make that discipline testable.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use uuid::Uuid;

use crate::error::ColumnarError;
use crate::plain::BlockColumn;
use crate::wal::InsertBlock;

/// One admitted WAL block waiting to become a part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemBlock {
    pub table_id: Uuid,
    pub block_seq: u64,
    pub lsn: u64,
    pub partition_id: String,
    pub row_count: u32,
    pub columns: BTreeMap<u16, BlockColumn>,
    pub min_ts: Option<i64>,
    pub max_ts: Option<i64>,
    /// Accounted bytes, fixed at admission so a later mutation cannot hide cost.
    pub accounted_bytes: u64,
}

impl MemBlock {
    pub fn from_insert(table_id: Uuid, lsn: u64, block: &InsertBlock) -> Self {
        Self {
            table_id,
            block_seq: block.block_seq,
            lsn,
            partition_id: block.partition_id.clone(),
            row_count: block.row_count,
            columns: block.columns.clone(),
            min_ts: block.min_ts,
            max_ts: block.max_ts,
            accounted_bytes: block.accounted_bytes(),
        }
    }
}

/// Table state, asserted in the flush tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemState {
    Accumulating,
    Flushing,
}

/// Per-table budget and flush trigger.
#[derive(Debug, Clone, Copy)]
pub struct MemTableConfig {
    pub max_memtable_bytes: u64,
    pub max_memtable_blocks: usize,
    /// Flush-by-age trigger, owned by the scheduler task (default 1 s).
    pub flush_interval: Duration,
}

impl Default for MemTableConfig {
    fn default() -> Self {
        Self {
            max_memtable_bytes: 64 * 1024 * 1024,
            max_memtable_blocks: 1024,
            flush_interval: Duration::from_secs(1),
        }
    }
}

#[derive(Debug)]
struct State {
    blocks: BTreeMap<u64, MemBlock>,
    bytes: u64,
    state: MemState,
    flushed_lsn: u64,
    last_flush: Instant,
}

/// A bounded, cloneable table memtable.
#[derive(Debug)]
pub struct MemTable {
    table_id: Uuid,
    config: MemTableConfig,
    state: Mutex<State>,
    /// Blocks admitted since construction; monotonic, used by flush metrics.
    admitted: AtomicU64,
}

impl MemTable {
    pub fn new(table_id: Uuid, config: MemTableConfig) -> Self {
        Self {
            table_id,
            config,
            state: Mutex::new(State {
                blocks: BTreeMap::new(),
                bytes: 0,
                state: MemState::Accumulating,
                flushed_lsn: 0,
                last_flush: Instant::now(),
            }),
            admitted: AtomicU64::new(0),
        }
    }

    pub fn table_id(&self) -> Uuid {
        self.table_id
    }

    pub fn config(&self) -> MemTableConfig {
        self.config
    }

    pub fn state(&self) -> MemState {
        self.state.lock().state
    }

    pub fn len(&self) -> usize {
        self.state.lock().blocks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn bytes(&self) -> u64 {
        self.state.lock().bytes
    }

    pub fn flushed_lsn(&self) -> u64 {
        self.state.lock().flushed_lsn
    }

    pub fn admitted(&self) -> u64 {
        self.admitted.load(Ordering::Relaxed)
    }

    pub fn block(&self, block_seq: u64) -> Option<MemBlock> {
        self.state.lock().blocks.get(&block_seq).cloned()
    }

    pub fn blocks(&self) -> Vec<MemBlock> {
        self.state.lock().blocks.values().cloned().collect()
    }

    /// Admit one block. Budget is checked and charged **before** the caller
    /// appends to the WAL; a refusal here means no durable row was written.
    pub fn insert(&self, block: MemBlock) -> Result<(), ColumnarError> {
        let reservation = self.reserve(block.accounted_bytes)?;
        reservation.commit(block);
        Ok(())
    }

    /// Charge the budget for a block that is about to become durable and return
    /// the guard that owns the charge (`T233`). The insert path reserves before
    /// the WAL append and commits after the group-commit `fdatasync`; every
    /// error return drops the guard, which releases the bytes. `abort` releases
    /// explicitly.
    pub fn reserve(&self, accounted_bytes: u64) -> Result<MemReservation<'_>, ColumnarError> {
        let mut state = self.state.lock();
        let observed = state.bytes.saturating_add(accounted_bytes).max(state.bytes);
        if observed > self.config.max_memtable_bytes
            || state.blocks.len() + 1 > self.config.max_memtable_blocks
        {
            let limit = if observed > self.config.max_memtable_bytes {
                self.config.max_memtable_bytes
            } else {
                self.config.max_memtable_blocks as u64
            };
            return Err(ColumnarError::quota("memtable", observed, limit));
        }
        state.bytes = observed;
        Ok(MemReservation {
            memtable: self,
            accounted_bytes,
            finished: false,
        })
    }

    /// Release a charge whose block never became visible. Saturating: a double
    /// release can never underflow the counter.
    fn release(&self, accounted_bytes: u64) {
        let mut state = self.state.lock();
        state.bytes = state.bytes.saturating_sub(accounted_bytes);
    }

    /// Insert a block whose bytes were already reserved. Visibility to readers
    /// is a later flush; this only makes the block replayable and counted.
    pub fn insert_admitted(&self, block: MemBlock) {
        self.record(block);
    }

    /// Re-insert a block whose charge was removed by a drain (a failed flush) or
    /// that was replayed at boot. Unlike [`MemTable::insert_admitted`], this
    /// re-charges the budget (`T233`), so a rollback never undercounts.
    pub fn insert_restored(&self, block: MemBlock) {
        let accounted = block.accounted_bytes;
        let mut state = self.state.lock();
        state.bytes = state.bytes.saturating_add(accounted);
        state.blocks.insert(block.block_seq, block);
        state.state = MemState::Accumulating;
        self.admitted.fetch_add(1, Ordering::Relaxed);
    }

    fn record(&self, block: MemBlock) {
        let mut state = self.state.lock();
        state.blocks.insert(block.block_seq, block);
        state.state = MemState::Accumulating;
        self.admitted.fetch_add(1, Ordering::Relaxed);
    }

    /// True when the age trigger asks the scheduler to start a flush.
    pub fn should_flush_by_age(&self, now: Instant) -> bool {
        let state = self.state.lock();
        !state.blocks.is_empty()
            && now.duration_since(state.last_flush) >= self.config.flush_interval
    }

    /// Drain exactly the blocks with `lsn <= target_lsn`, oldest first.
    ///
    /// `flushed_lsn` is monotonic: a later, smaller target never lowers it.
    pub fn drain_at_or_below(&self, target_lsn: u64) -> Vec<MemBlock> {
        let mut state = self.state.lock();
        state.state = MemState::Flushing;
        let drained: Vec<u64> = state
            .blocks
            .iter()
            .filter(|(_, block)| block.lsn <= target_lsn)
            .map(|(seq, _)| *seq)
            .collect();
        let mut out = Vec::with_capacity(drained.len());
        for seq in drained {
            if let Some(block) = state.blocks.remove(&seq) {
                state.bytes = state.bytes.saturating_sub(block.accounted_bytes);
                state.flushed_lsn = state.flushed_lsn.max(block.lsn);
                out.push(block);
            }
        }
        state.state = MemState::Accumulating;
        state.last_flush = Instant::now();
        out
    }

    /// Record a proven durable watermark without draining (flush could not keep
    /// up). Never decreases.
    pub fn advance_flushed_lsn(&self, lsn: u64) {
        let mut state = self.state.lock();
        state.flushed_lsn = state.flushed_lsn.max(lsn);
    }
}

/// A reserved memtable charge (`T233`). Dropping without `commit`/`abort`
/// releases it, so every post-reserve error path in the async insert restores
/// `memtable.bytes()` without a line-by-line release.
pub struct MemReservation<'a> {
    memtable: &'a MemTable,
    accounted_bytes: u64,
    finished: bool,
}

impl MemReservation<'_> {
    /// Keep the charge and publish the block into the memtable.
    pub fn commit(mut self, block: MemBlock) {
        self.memtable.insert_admitted(block);
        self.finished = true;
    }

    /// Drop the charge: the block never became durable.
    pub fn abort(mut self) {
        self.memtable.release(self.accounted_bytes);
        self.finished = true;
    }
}

impl Drop for MemReservation<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.memtable.release(self.accounted_bytes);
        }
    }
}

/// Per-table budgets. Two tables never share one memtable budget.
/// (Defined in `engine.rs`; re-exported here for the memtable tests.)
pub use crate::engine::EngineBudget;

// -- guard discipline -------------------------------------------------------

thread_local! {
    static GUARD_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// How many synchronous table guards the current thread holds. Tests assert it
/// is `0` at every `.await` point in the insert path.
pub fn debug_guard_depth() -> u32 {
    GUARD_DEPTH.with(std::cell::Cell::get)
}

struct HeldGuard;

impl HeldGuard {
    fn new() -> Self {
        GUARD_DEPTH.with(|depth| depth.set(depth.get() + 1));
        Self
    }
}

impl Drop for HeldGuard {
    fn drop(&mut self) {
        GUARD_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

#[derive(Debug)]
struct GuardState {
    next_block_seq: u64,
    next_part_seq: u64,
}

/// The table write guard: seq allocation happens under the guard, the durable
/// append happens outside it, and the memtable insert re-takes it.
#[derive(Debug)]
pub struct TableWriteGuard {
    state: Mutex<GuardState>,
}

impl TableWriteGuard {
    pub fn new(next_block_seq: u64, next_part_seq: u64) -> Self {
        Self {
            state: Mutex::new(GuardState {
                next_block_seq,
                next_part_seq,
            }),
        }
    }

    /// Allocate one `block_seq`. The guard is released before returning.
    pub fn allocate_block_seq(&self) -> u64 {
        let _held = HeldGuard::new();
        let mut state = self.state.lock();
        let seq = state.next_block_seq;
        state.next_block_seq = state.next_block_seq.saturating_add(1);
        seq
    }

    /// Allocate one `part_seq`.
    pub fn allocate_part_seq(&self) -> u64 {
        let _held = HeldGuard::new();
        let mut state = self.state.lock();
        let seq = state.next_part_seq;
        state.next_part_seq = state.next_part_seq.saturating_add(1);
        seq
    }

    pub fn next_block_seq(&self) -> u64 {
        self.state.lock().next_block_seq
    }

    pub fn next_part_seq(&self) -> u64 {
        self.state.lock().next_part_seq
    }

    /// `025` W4 T185/T187: a transferred/merged part may carry a sequence a
    /// local flush has not allocated yet. Raising the allocator here is what
    /// keeps the next flush from reusing an immutable part name and overwriting
    /// the bytes another replica published.
    pub fn advance_part_seq(&self, next: u64) {
        let mut state = self.state.lock();
        state.next_part_seq = state.next_part_seq.max(next);
    }

    /// The insert sequence: allocate under the guard, append **outside** it,
    /// then re-take the guard. The debug hook fires at the await boundary.
    pub async fn append_sequenced<F, Fut>(&self, append: F) -> Result<u64, ColumnarError>
    where
        F: FnOnce(u64) -> Fut,
        Fut: std::future::Future<Output = Result<(), ColumnarError>>,
    {
        let block_seq = self.allocate_block_seq();
        debug_assert_eq!(
            debug_guard_depth(),
            0,
            "TableWriteGuard must not be held across the durable append"
        );
        append(block_seq).await?;
        debug_assert_eq!(
            debug_guard_depth(),
            0,
            "TableWriteGuard must not be held across an await"
        );
        // Re-take the guard for the memtable insert leg.
        let _held = HeldGuard::new();
        Ok(block_seq)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plain::encode_column;
    use spacestorage_query::relational::LiteralValue;
    use spacestorage_types::ValueDomain;
    use std::sync::atomic::AtomicU32;
    use std::sync::Arc;

    fn block(block_seq: u64, lsn: u64, bytes: usize) -> MemBlock {
        let values: Vec<LiteralValue> = (0..4).map(LiteralValue::UInt).collect();
        let plain = encode_column(ValueDomain::Uint64, &values).unwrap();
        let mut plain = plain;
        plain.resize(bytes.max(plain.len()), 0);
        MemBlock {
            table_id: Uuid::from_u128(1),
            block_seq,
            lsn,
            partition_id: String::new(),
            row_count: 4,
            columns: BTreeMap::from([(
                0,
                BlockColumn {
                    column_id: 0,
                    domain: ValueDomain::Uint64,
                    plain,
                    nulls: None,
                },
            )]),
            min_ts: None,
            max_ts: None,
            accounted_bytes: bytes as u64,
        }
    }

    /// T060: budget refusal is `241` with observed and limit, before durability.
    #[test]
    fn memtable_refuses_over_budget_241_before_the_block_becomes_durable() {
        let table = MemTable::new(
            Uuid::from_u128(1),
            MemTableConfig {
                max_memtable_bytes: 100,
                max_memtable_blocks: 10,
                flush_interval: Duration::from_secs(1),
            },
        );
        table.insert(block(1, 1, 60)).unwrap();
        let error = table.insert(block(2, 2, 60)).unwrap_err();
        match error {
            ColumnarError::Quota {
                what,
                observed,
                limit,
            } => {
                assert_eq!(what, "memtable");
                assert_eq!(observed, 120);
                assert_eq!(limit, 100);
            }
            other => panic!("expected quota, got {other:?}"),
        }
        assert!(table.block(2).is_none());
        assert_eq!(table.len(), 1);
    }

    /// T060: a flush drains only blocks at or below its target `lsn`.
    #[test]
    fn flush_drains_only_blocks_at_or_below_target_lsn() {
        let table = MemTable::new(Uuid::from_u128(1), MemTableConfig::default());
        for (seq, lsn) in [(1, 10), (2, 20), (3, 30)] {
            table.insert(block(seq, lsn, 8)).unwrap();
        }
        let drained = table.drain_at_or_below(20);
        assert_eq!(
            drained.iter().map(|block| block.lsn).collect::<Vec<_>>(),
            vec![10, 20]
        );
        assert_eq!(table.len(), 1);
        assert_eq!(table.block(3).unwrap().lsn, 30);
        assert_eq!(table.state(), MemState::Accumulating);
    }

    /// T060: `flushed_lsn` is a high-water mark and never decreases.
    #[test]
    fn flushed_lsn_never_decreases() {
        let table = MemTable::new(Uuid::from_u128(1), MemTableConfig::default());
        table.insert(block(1, 30, 8)).unwrap();
        table.drain_at_or_below(30);
        assert_eq!(table.flushed_lsn(), 30);
        table.insert(block(2, 5, 8)).unwrap();
        table.drain_at_or_below(5);
        assert_eq!(table.flushed_lsn(), 30);
        table.advance_flushed_lsn(10);
        assert_eq!(table.flushed_lsn(), 30);
    }

    /// T060: a concurrent insert during a flush is neither lost nor duplicated.
    #[test]
    fn a_concurrent_insert_during_flush_is_neither_lost_nor_duplicated() {
        let table = Arc::new(MemTable::new(Uuid::from_u128(1), MemTableConfig::default()));
        table.insert(block(1, 10, 8)).unwrap();
        table.insert(block(2, 20, 8)).unwrap();

        let flushing = {
            let table = Arc::clone(&table);
            std::thread::spawn(move || table.drain_at_or_below(20))
        };
        // Racing insert with an lsn above the flush target.
        table.insert(block(3, 30, 8)).unwrap();
        let drained = flushing.join().unwrap();

        let mut seen: Vec<u64> = drained.iter().map(|block| block.block_seq).collect();
        seen.extend(table.blocks().iter().map(|block| block.block_seq));
        seen.sort_unstable();
        assert_eq!(seen, vec![1, 2, 3]);
        assert_eq!(seen.len(), 3, "no block appears twice");
        assert!(table.block(3).is_some());
    }

    /// T063: the guard is released at every await point in the insert sequence.
    #[tokio::test]
    async fn guard_is_never_held_across_await() {
        let guard = TableWriteGuard::new(0, 0);
        let observed = Arc::new(AtomicU32::new(u32::MAX));
        let probe = Arc::clone(&observed);
        let seq = guard
            .append_sequenced(|block_seq| {
                let probe = Arc::clone(&probe);
                async move {
                    probe.store(debug_guard_depth(), Ordering::SeqCst);
                    assert_eq!(block_seq, 0);
                    Ok(())
                }
            })
            .await
            .unwrap();
        assert_eq!(seq, 0);
        assert_eq!(
            observed.load(Ordering::SeqCst),
            0,
            "the guard must be released before awaiting the durable append"
        );
        assert_eq!(debug_guard_depth(), 0);
        assert_eq!(guard.next_block_seq(), 1);
    }

    fn budget(max_bytes: u64, max_blocks: u64) -> MemTableConfig {
        MemTableConfig {
            max_memtable_bytes: max_bytes,
            max_memtable_blocks: max_blocks as usize,
            flush_interval: std::time::Duration::from_secs(1),
        }
    }

    /// T233: a reservation that is dropped without committing releases the
    /// budget, so an error after `reserve` cannot leak bytes.
    #[test]
    fn dropped_reservation_releases_the_charge() {
        let table = MemTable::new(Uuid::from_u128(1), budget(100, 2));
        {
            let reservation = table.reserve(60).unwrap();
            assert_eq!(table.bytes(), 60);
            drop(reservation);
        }
        assert_eq!(table.bytes(), 0);
        assert_eq!(table.len(), 0);
        table.reserve(100).unwrap().abort();
        assert_eq!(table.bytes(), 0, "abort also releases");
    }

    /// T233: commit keeps the charge and publishes the block.
    #[test]
    fn committed_reservation_keeps_the_charge_and_the_block() {
        let table = MemTable::new(Uuid::from_u128(1), budget(100, 2));
        table.reserve(60).unwrap().commit(block(1, 1, 60));
        assert_eq!(table.bytes(), 60);
        assert_eq!(table.len(), 1);
        assert!(table.block(1).is_some());
    }

    /// T233: a failed flush drains the charge and then restores it on rollback.
    #[test]
    fn insert_restored_recharges_after_a_drain() {
        let table = MemTable::new(Uuid::from_u128(1), budget(100, 2));
        table.insert(block(1, 1, 60)).unwrap();
        assert_eq!(table.bytes(), 60);

        let drained = table.drain_at_or_below(1);
        assert_eq!(drained.len(), 1);
        assert_eq!(table.bytes(), 0, "a drain removes the charge");

        for block in drained {
            table.insert_restored(block);
        }
        assert_eq!(table.bytes(), 60, "rollback must re-charge the block");
        assert_eq!(table.len(), 1);
        assert!(table.block(1).is_some());
    }
}
