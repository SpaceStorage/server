//! Point lifecycle, versions, write ordering, durable WAL (020 T040/T070/T077–T080/T138).
//!
//! Phase 3 owns the in-memory point store: upsert with duplicate-id last-write
//! wins, a monotonic version, delete, retrieve, and the FR-101 expected-version
//! conflict. The WAL/durability wiring is additive from the durability story.

use crate::error::VectorError;
use crate::model::payload::{delete_field, PayloadOp};
use crate::model::payload::set_field as set_payload_field;
use crate::model::point::{Point, PointInput};
use serde_json::Value;
use std::collections::BTreeMap;

/// The declared write ordering (FR-102). It maps onto the `013`
/// acknowledgement/durability contract: `weak` acks on the in-memory write,
/// `medium` on the durability enqueue, and `strong` only after the durable
/// `013` contract is met (a wait that runs on the blocking pool, never an
/// in-memory write alone).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WriteOrdering {
    #[default]
    Weak,
    Medium,
    Strong,
}

impl WriteOrdering {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Weak => "weak",
            Self::Medium => "medium",
            Self::Strong => "strong",
        }
    }

    /// Parse a canonical name (FR-102).
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "weak" => Some(Self::Weak),
            "medium" => Some(Self::Medium),
            "strong" => Some(Self::Strong),
            _ => None,
        }
    }

    /// Whether the ordering demands a durable (post-fsync) acknowledgement
    /// rather than an in-memory one (`013`).
    pub fn requires_durability(self) -> bool {
        matches!(self, Self::Medium | Self::Strong)
    }
}

/// What an acknowledgement counted (`013`): a memory-resident write or a durable
/// (fsynced) WAL write. A memory ack MUST NOT be claimed crash-durable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AckKind {
    Memory,
    Durable,
}

impl AckKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::Durable => "durable",
        }
    }
}

/// The `013` durability contract the engine acknowledges through. For a `strong`
/// write `confirm` runs on the bounded blocking pool (constitution II). The
/// default sink is memory-only; a persistent WAL sink is attached by the
/// durability story (T138/T141), which turns a `strong` ack durable.
pub trait DurabilitySink: Send + Sync {
    fn confirm(&self, ordering: WriteOrdering) -> AckKind;
}

/// The default memory-only durability sink: nothing is crash-durable here, so
/// `medium`/`strong` report deferred durability rather than a silent claim.
#[derive(Debug, Default)]
pub struct MemoryDurabilitySink;

impl DurabilitySink for MemoryDurabilitySink {
    fn confirm(&self, _ordering: WriteOrdering) -> AckKind {
        AckKind::Memory
    }
}

/// The acknowledgement of one point mutation (FR-101/FR-102). The fields make
/// the write-ordering difference between `weak` and `strong` observable without
/// over-claiming durability.
#[derive(Debug, Clone, PartialEq)]
pub struct WriteAck {
    pub id: String,
    pub version: u64,
    pub ordering: WriteOrdering,
    pub ack: AckKind,
    /// True when the ack waited on the durability path (blocking pool) rather
    /// than returning an in-memory write alone.
    pub durability_waited: bool,
    /// True when the requested ordering could not be met by the attached sink,
    /// so durability is deferred to the persistent WAL path (T138/T141).
    pub durability_deferred: bool,
    pub notes: Vec<String>,
}

/// One operation of a mixed point-lifecycle batch (FR-100/FR-075). Each variant
/// carries an optional expected version for optimistic concurrency (FR-101).
#[derive(Debug, Clone, PartialEq)]
pub enum PointOp {
    Upsert {
        input: PointInput,
        expected: Option<u64>,
    },
    UpdateVectors {
        id: String,
        vector_name: String,
        vector: Vec<f32>,
        expected: Option<u64>,
    },
    UpdatePayload {
        id: String,
        op: PayloadOp,
        expected: Option<u64>,
    },
    Delete {
        id: String,
        expected: Option<u64>,
    },
}

impl PointOp {
    pub fn upsert(input: PointInput) -> Self {
        Self::Upsert { input, expected: None }
    }

    pub fn update_vectors(id: &str, vector_name: &str, vector: Vec<f32>) -> Self {
        Self::UpdateVectors {
            id: id.to_string(),
            vector_name: vector_name.to_string(),
            vector,
            expected: None,
        }
    }

    pub fn update_payload(id: &str, op: PayloadOp) -> Self {
        Self::UpdatePayload {
            id: id.to_string(),
            op,
            expected: None,
        }
    }

    pub fn delete(id: &str) -> Self {
        Self::Delete {
            id: id.to_string(),
            expected: None,
        }
    }

    /// Attach an expected version (optimistic concurrency, FR-101).
    pub fn expected(self, expected: u64) -> Self {
        match self {
            Self::Upsert { input, .. } => Self::Upsert { input, expected: Some(expected) },
            Self::UpdateVectors { id, vector_name, vector, .. } => Self::UpdateVectors {
                id,
                vector_name,
                vector,
                expected: Some(expected),
            },
            Self::UpdatePayload { id, op, .. } => {
                Self::UpdatePayload { id, op, expected: Some(expected) }
            }
            Self::Delete { id, .. } => Self::Delete { id, expected: Some(expected) },
        }
    }

    /// The point id this operation targets.
    pub fn id(&self) -> &str {
        match self {
            Self::Upsert { input, .. } => &input.id,
            Self::UpdateVectors { id, .. } | Self::UpdatePayload { id, .. } | Self::Delete { id, .. } => id,
        }
    }
}

/// Delete-by-vector request: remove the `limit` points nearest `query` on
/// `vector_name` under that vector's metric (FR-100).
#[derive(Debug, Clone, PartialEq)]
pub struct DeleteByVector {
    pub vector_name: String,
    pub query: Vec<f32>,
    pub limit: usize,
}

impl DeleteByVector {
    pub fn new(vector_name: &str, query: Vec<f32>, limit: usize) -> Self {
        Self {
            vector_name: vector_name.to_string(),
            query,
            limit,
        }
    }
}

/// The effect of one applied (or permissively ignored) [`PointOp`].
#[derive(Debug, Clone, PartialEq)]
pub struct OpOutcome {
    pub ok: bool,
    pub version: Option<u64>,
}

/// One per-operation outcome in a batch upsert/delete (FR-020/FR-075).
#[derive(Debug, Clone, PartialEq)]
pub struct OperationOutcome {
    pub index: usize,
    pub id: String,
    pub ok: bool,
    /// The named refusal code/message when `ok` is false.
    pub error: Option<String>,
    /// The point version this operation produced, when it produced one.
    pub version: Option<u64>,
}

/// The result of a batch: every operation's own outcome (SC-013).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BatchOutcome {
    pub operations: Vec<OperationOutcome>,
    pub succeeded: usize,
    pub failed: usize,
}

impl BatchOutcome {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, outcome: OperationOutcome) {
        if outcome.ok {
            self.succeeded += 1;
        } else {
            self.failed += 1;
        }
        self.operations.push(outcome);
    }
}

/// The collection's points, keyed by id, with a monotonic version counter
/// (FR-100/FR-101).
#[derive(Debug, Default, Clone)]
pub struct PointStore {
    points: BTreeMap<String, Point>,
    next_version: u64,
    /// Logical tombstones of deleted points (`013`): id → delete version. The
    /// point is physically removed from `points` at the same time, so a search
    /// concurrent with a delete sees the point or does not — never a torn record
    /// (FR-103). Vacuum drops the tombstone once it is no longer required.
    tombstones: BTreeMap<String, u64>,
}

impl PointStore {
    pub fn new() -> Self {
        Self {
            points: BTreeMap::new(),
            next_version: 1,
            tombstones: BTreeMap::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.points.len()
    }

    pub fn is_empty(&self) -> bool {
        self.points.is_empty()
    }

    pub fn get(&self, id: &str) -> Option<&Point> {
        self.points.get(id)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Point> {
        self.points.values()
    }

    pub fn keys(&self) -> Vec<String> {
        self.points.keys().cloned().collect()
    }

    /// Upsert one named vector (and optional payload) for `id`: last-write-wins
    /// per supplied vector, advancing the version (FR-100/FR-101).
    pub fn upsert_vector(
        &mut self,
        id: &str,
        vector_name: &str,
        elements: Vec<f32>,
        payload: Option<Value>,
    ) -> u64 {
        let version = self.bump();
        let entry = self
            .points
            .entry(id.to_string())
            .or_insert_with(|| Point::new(id));
        entry.vectors.insert(vector_name.to_string(), elements);
        if payload.is_some() {
            entry.payload = payload;
        }
        entry.version = version;
        version
    }

    /// Refuse a write when a supplied expected version does not match the point's
    /// current version (0 when the point is absent) — optimistic concurrency
    /// with nothing stored on a conflict (FR-101).
    pub fn check_version(&self, id: &str, expected: Option<u64>) -> Result<(), VectorError> {
        if let Some(expected) = expected {
            let actual = self.points.get(id).map(|p| p.version).unwrap_or(0);
            if actual != expected {
                return Err(VectorError::VersionConflict {
                    point_id: id.to_string(),
                    expected,
                    actual,
                });
            }
        }
        Ok(())
    }

    /// Upsert one named-vector contribution gated on an expected version
    /// (FR-100/FR-101).
    pub fn upsert_vector_expected(
        &mut self,
        id: &str,
        vector_name: &str,
        elements: Vec<f32>,
        payload: Option<Value>,
        expected: Option<u64>,
    ) -> Result<u64, VectorError> {
        self.check_version(id, expected)?;
        Ok(self.upsert_vector(id, vector_name, elements, payload))
    }

    /// Update one named vector of an existing point, advancing the version
    /// (FR-100/FR-101). A missing point is refused naming the id.
    pub fn update_vector(
        &mut self,
        id: &str,
        vector_name: &str,
        elements: Vec<f32>,
        expected: Option<u64>,
    ) -> Result<u64, VectorError> {
        if !self.points.contains_key(id) {
            return Err(VectorError::InvalidParameter {
                parameter: "id",
                detail: format!("point {id} does not exist"),
            });
        }
        self.check_version(id, expected)?;
        let version = self.bump();
        let entry = self.points.get_mut(id).expect("checked");
        entry.vectors.insert(vector_name.to_string(), elements);
        entry.version = version;
        Ok(version)
    }

    /// Upsert a whole point, refusing a stale expected version with nothing
    /// stored (FR-101).
    pub fn upsert_expected(
        &mut self,
        mut point: Point,
        expected: Option<u64>,
    ) -> Result<u64, VectorError> {
        self.check_version(&point.id, expected)?;
        let version = self.bump();
        point.version = version;
        self.points.insert(point.id.clone(), point);
        Ok(version)
    }

    /// Delete a point, recording a logical tombstone and physically removing it
    /// in the same critical section (`013` logical-then-physical, FR-103). A
    /// search concurrent with a delete sees the point or does not — never a torn
    /// record. Returns whether a point was removed.
    pub fn delete(&mut self, id: &str) -> bool {
        if self.points.remove(id).is_some() {
            let version = self.bump();
            self.tombstones.insert(id.to_string(), version);
            true
        } else {
            false
        }
    }

    /// Delete gated on an expected version (FR-100/FR-101).
    pub fn delete_expected(&mut self, id: &str, expected: Option<u64>) -> Result<bool, VectorError> {
        self.check_version(id, expected)?;
        Ok(self.delete(id))
    }

    /// The logical tombstone version of a deleted point, if any (FR-103).
    pub fn tombstone(&self, id: &str) -> Option<u64> {
        self.tombstones.get(id).copied()
    }

    /// Number of live tombstones (`013`).
    pub fn tombstone_count(&self) -> usize {
        self.tombstones.len()
    }

    /// Drop tombstones once they are no longer required (physical vacuum,
    /// FR-094/FR-103). Returns how many were dropped.
    pub fn vacuum_tombstones(&mut self) -> usize {
        let n = self.tombstones.len();
        self.tombstones.clear();
        n
    }

    /// The next version that will be assigned (the index forward-only bound).
    pub fn current_version(&self) -> u64 {
        self.next_version
    }

    /// Apply a payload mutation (`set`/`delete`/`overwrite`/`clear`, nested
    /// paths), advancing the version (FR-065/FR-101). A missing point is refused.
    pub fn update_payload(&mut self, id: &str, op: PayloadOp) -> Result<u64, VectorError> {
        if !self.points.contains_key(id) {
            return Err(VectorError::InvalidParameter {
                parameter: "id",
                detail: format!("point {id} does not exist"),
            });
        }
        let version = self.bump();
        let entry = self.points.get_mut(id).expect("checked");
        match op {
            PayloadOp::Clear => entry.payload = None,
            PayloadOp::Overwrite(value) => entry.payload = Some(value),
            PayloadOp::Set(Value::Object(map)) => {
                let mut payload = entry
                    .payload
                    .take()
                    .filter(Value::is_object)
                    .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
                for (path, value) in map {
                    set_payload_field(&mut payload, &path, value);
                }
                entry.payload = Some(payload);
            }
            PayloadOp::Set(_) => {
                return Err(VectorError::InvalidParameter {
                    parameter: "payload",
                    detail: "set expects an object of path → value".into(),
                });
            }
            PayloadOp::Delete(paths) => {
                if let Some(payload) = entry.payload.as_mut() {
                    for path in paths {
                        delete_field(payload, &path);
                    }
                }
            }
        }
        entry.version = version;
        Ok(version)
    }

    pub fn clear(&mut self) {
        self.points.clear();
        self.tombstones.clear();
    }

    /// Replace the store from a snapshot, restoring the point versions and the
    /// next-version counter (FR-093).
    pub fn restore(&mut self, points: Vec<Point>, next_version: u64) {
        self.points = points.into_iter().map(|p| (p.id.clone(), p)).collect();
        self.next_version = next_version.max(1);
        self.tombstones.clear();
    }

    fn bump(&mut self) -> u64 {
        let version = self.next_version;
        self.next_version += 1;
        version
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upsert_is_last_write_wins_and_advances_the_version() {
        let mut store = PointStore::new();
        let v1 = store.upsert_vector("p1", "dense", vec![1.0, 0.0], None);
        let v2 = store.upsert_vector("p1", "dense", vec![0.0, 1.0], None);
        assert!(v2 > v1);
        assert_eq!(store.len(), 1);
        assert_eq!(store.get("p1").unwrap().vectors["dense"], vec![0.0, 1.0]);
        assert_eq!(store.get("p1").unwrap().version, v2);
    }

    #[test]
    fn a_stale_expected_version_is_refused_with_nothing_stored() {
        let mut store = PointStore::new();
        store.upsert_vector("p1", "dense", vec![1.0], None);
        let actual = store.get("p1").unwrap().version;
        let err = store
            .upsert_expected(Point::new("p1"), Some(actual + 5))
            .unwrap_err();
        assert!(matches!(err, VectorError::VersionConflict { .. }));
        assert_eq!(store.get("p1").unwrap().version, actual);
    }

    #[test]
    fn delete_is_logical_then_absent() {
        let mut store = PointStore::new();
        store.upsert_vector("p1", "dense", vec![1.0], None);
        assert!(store.delete("p1"));
        assert!(store.get("p1").is_none());
        assert!(!store.delete("p1"));
    }

    /// T050 (FR-065/FR-101): `update payload` `set`/`delete`/`overwrite`/`clear`,
    /// including nested paths, each advancing the version.
    #[test]
    fn update_payload_ops_apply_exactly_and_advance_the_version() {
        let mut store = PointStore::new();
        let v1 = store.upsert_vector("p1", "dense", vec![1.0], Some(serde_json::json!({"a": 1})));

        // set with a nested path creates intermediate objects and merges.
        let v2 = store
            .update_payload("p1", PayloadOp::set(serde_json::json!({"b.c": 2, "a": 9})))
            .unwrap();
        assert!(v2 > v1);
        assert_eq!(
            store.get("p1").unwrap().payload,
            Some(serde_json::json!({"a": 9, "b": {"c": 2}}))
        );
        assert_eq!(store.get("p1").unwrap().version, v2);

        // delete a nested path.
        let v3 = store.update_payload("p1", PayloadOp::delete(vec!["b.c"])).unwrap();
        assert!(v3 > v2);
        assert_eq!(
            store.get("p1").unwrap().payload,
            Some(serde_json::json!({"a": 9, "b": {}}))
        );

        // overwrite replaces the whole payload.
        let v4 = store
            .update_payload("p1", PayloadOp::overwrite(serde_json::json!({"z": true})))
            .unwrap();
        assert!(v4 > v3);
        assert_eq!(
            store.get("p1").unwrap().payload,
            Some(serde_json::json!({"z": true}))
        );

        // clear removes the payload.
        let v5 = store.update_payload("p1", PayloadOp::clear()).unwrap();
        assert!(v5 > v4);
        assert_eq!(store.get("p1").unwrap().payload, None);
        assert_eq!(store.get("p1").unwrap().version, v5);
    }

    #[test]
    fn update_payload_on_a_missing_point_is_refused() {
        let mut store = PointStore::new();
        assert!(store.update_payload("nope", PayloadOp::clear()).is_err());
    }

    /// T077 (FR-101): monotonic versions + expected-version CAS — the current
    /// version succeeds and advances; a stale one is refused with nothing stored.
    #[test]
    fn expected_version_cas_is_optimistic_concurrency() {
        let mut store = PointStore::new();
        let v1 = store.upsert_vector("p1", "dense", vec![1.0], None);
        assert_eq!(store.check_version("p1", Some(v1)), Ok(()));
        // Current version succeeds and advances.
        let v2 = store
            .upsert_vector_expected("p1", "dense", vec![2.0], None, Some(v1))
            .unwrap();
        assert!(v2 > v1);
        // The now-stale version is refused with nothing stored.
        let err = store
            .upsert_vector_expected("p1", "dense", vec![3.0], None, Some(v1))
            .unwrap_err();
        assert!(matches!(err, VectorError::VersionConflict { .. }));
        assert_eq!(store.get("p1").unwrap().version, v2);
        assert_eq!(store.get("p1").unwrap().vectors["dense"], vec![2.0]);
        // A write with no expectation is ungated.
        assert!(store
            .upsert_vector_expected("p1", "dense", vec![4.0], None, None)
            .is_ok());
    }

    /// T080 (FR-100): update-vectors requires an existing point and advances the
    /// version; a missing point is refused naming the id.
    #[test]
    fn update_vectors_requires_an_existing_point_and_advances() {
        let mut store = PointStore::new();
        assert!(store.update_vector("gone", "dense", vec![1.0], None).is_err());
        let v1 = store.upsert_vector("p1", "dense", vec![1.0, 0.0], None);
        let v2 = store.update_vector("p1", "dense", vec![0.0, 1.0], None).unwrap();
        assert!(v2 > v1);
        assert_eq!(store.get("p1").unwrap().vectors["dense"], vec![0.0, 1.0]);
        // A stale expected version is refused.
        let err = store
            .update_vector("p1", "dense", vec![1.0, 1.0], Some(v1))
            .unwrap_err();
        assert!(matches!(err, VectorError::VersionConflict { .. }));
    }

    /// T079 (FR-103): deletion is logical-then-physical — the point is gone from
    /// the store in the same critical section, a tombstone records the delete
    /// version, and vacuum physically drops the tombstone.
    #[test]
    fn deletion_records_a_tombstone_then_vacuum_drops_it() {
        let mut store = PointStore::new();
        let v1 = store.upsert_vector("p1", "dense", vec![1.0], None);
        assert_eq!(store.tombstone("p1"), None);
        assert!(store.delete("p1"));
        assert!(store.get("p1").is_none());
        let tomb = store.tombstone("p1").expect("tombstone recorded");
        assert!(tomb > v1);
        assert_eq!(store.tombstone_count(), 1);
        // A repeat delete of an absent point records nothing new.
        assert!(!store.delete("p1"));
        assert_eq!(store.tombstone_count(), 1);
        assert_eq!(store.vacuum_tombstones(), 1);
        assert_eq!(store.tombstone("p1"), None);
    }

    /// T079 (FR-103): a reader concurrent with a delete never observes a torn
    /// record — it sees the full point or nothing.
    #[test]
    fn a_concurrent_reader_never_sees_a_torn_record() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        let store = Arc::new(parking_lot::Mutex::new(PointStore::new()));
        store.lock().upsert_vector(
            "p1",
            "dense",
            vec![1.0, 2.0, 3.0],
            Some(serde_json::json!({"g": 1})),
        );

        let done = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(AtomicBool::new(false));
        let reader_store = Arc::clone(&store);
        let reader_done = Arc::clone(&done);
        let reader_seen = Arc::clone(&seen);
        let reader = std::thread::spawn(move || {
            while !reader_done.load(Ordering::Relaxed) {
                let st = reader_store.lock();
                if let Some(p) = st.get("p1") {
                    // A torn record would be present-but-partially-written.
                    assert_eq!(p.vectors["dense"], vec![1.0, 2.0, 3.0]);
                    assert_eq!(p.payload, Some(serde_json::json!({"g": 1})));
                    reader_seen.store(true, Ordering::Relaxed);
                }
            }
        });

        // Wait for the reader to observe the full point once before the delete
        // stress loop. Without this handshake a tight writer loop can starve the
        // reader for the whole run, which is a scheduling artefact, not a torn
        // record; the invariant under test is that any observation is complete.
        let mut spins = 0u32;
        while !seen.load(Ordering::Relaxed) {
            std::thread::yield_now();
            spins += 1;
            assert!(spins < 1_000_000, "the reader never observed the full point");
        }

        // Re-insert the full point then delete it repeatedly: under the lock a
        // reader sees the complete record or nothing, never a partial write.
        for _ in 0..2_000 {
            store.lock().upsert_vector(
                "p1",
                "dense",
                vec![1.0, 2.0, 3.0],
                Some(serde_json::json!({"g": 1})),
            );
            store.lock().delete("p1");
            std::thread::yield_now();
        }
        done.store(true, Ordering::Relaxed);
        reader.join().unwrap();
        assert!(
            seen.load(Ordering::Relaxed),
            "the reader must have observed the full point at least once"
        );
    }
}
