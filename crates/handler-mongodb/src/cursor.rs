//! Connection-local cursor map (`CursorPortal` shape, data-model §6).
//!
//! Cursors are materialized once, under `Limits::check_result`; `getMore`
//! copies the next slice. They never reach the catalog and do not survive a
//! restart or a disconnect.

use std::collections::HashMap;

use bson::Document;
use spacestorage_query::document_scan::FindContinuation;
use spacestorage_types::ContainerId;

use crate::error::MongoError;

/// Continuation state for `find` over a non-document container (`INV-006`).
#[derive(Debug, Clone)]
pub struct FallbackKvContinuation {
    pub container: ContainerId,
    pub descending: bool,
    pub skip_remaining: usize,
    pub limit_remaining: Option<usize>,
    pub marker: Option<String>,
    pub pending_keys: Vec<String>,
    pub pending_pos: usize,
}

/// A materialized or lazy cursor.
#[derive(Debug, Clone)]
pub struct MongoCursor {
    pub namespace: String,
    pub collection: String,
    pub rows: Vec<Document>,
    pub pos: usize,
    pub lazy: Option<FindContinuation>,
    pub fallback_kv: Option<FallbackKvContinuation>,
}

/// Connection-local cursor map. Ids are nonzero `i64`; `0` in a reply means the
/// cursor is exhausted and already dropped.
#[derive(Debug, Default)]
pub struct CursorMap {
    next_id: i64,
    cursors: HashMap<i64, MongoCursor>,
}

impl CursorMap {
    pub fn new() -> Self {
        Self {
            next_id: 1,
            cursors: HashMap::new(),
        }
    }

    pub fn insert(
        &mut self,
        namespace: impl Into<String>,
        collection: impl Into<String>,
        rows: Vec<Document>,
    ) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        self.cursors.insert(
            id,
            MongoCursor {
                namespace: namespace.into(),
                collection: collection.into(),
                rows,
                pos: 0,
                lazy: None,
                fallback_kv: None,
            },
        );
        id
    }

    /// Insert a lazy cursor whose remaining rows are produced on `getMore`.
    pub fn insert_lazy(
        &mut self,
        namespace: impl Into<String>,
        collection: impl Into<String>,
        continuation: FindContinuation,
    ) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        self.cursors.insert(
            id,
            MongoCursor {
                namespace: namespace.into(),
                collection: collection.into(),
                rows: Vec::new(),
                pos: 0,
                lazy: Some(continuation),
                fallback_kv: None,
            },
        );
        id
    }

    pub fn insert_fallback_kv(
        &mut self,
        namespace: impl Into<String>,
        collection: impl Into<String>,
        state: FallbackKvContinuation,
    ) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        self.cursors.insert(
            id,
            MongoCursor {
                namespace: namespace.into(),
                collection: collection.into(),
                rows: Vec::new(),
                pos: 0,
                lazy: None,
                fallback_kv: Some(state),
            },
        );
        id
    }

    pub fn get(&self, id: i64) -> Option<&MongoCursor> {
        self.cursors.get(&id)
    }

    pub fn get_mut(&mut self, id: i64) -> Option<&mut MongoCursor> {
        self.cursors.get_mut(&id)
    }

    pub fn remove(&mut self, id: i64) -> Option<MongoCursor> {
        self.cursors.remove(&id)
    }

    /// Take the next `batch` rows. The cursor is dropped when exhausted.
    pub fn take(
        &mut self,
        id: i64,
        batch: usize,
    ) -> Result<(Vec<Document>, bool), MongoError> {
        let cursor = self
            .cursors
            .get_mut(&id)
            .ok_or_else(|| MongoError::cursor_not_found(id))?;
        let end = (cursor.pos + batch.max(1)).min(cursor.rows.len());
        let out: Vec<Document> = cursor.rows[cursor.pos..end].to_vec();
        cursor.pos = end;
        let exhausted = cursor.pos >= cursor.rows.len();
        if exhausted {
            self.cursors.remove(&id);
        }
        Ok((out, exhausted))
    }

    /// Drop the ids that exist; unknown ids are ignored and reported nowhere.
    pub fn kill(&mut self, ids: &[i64]) -> Vec<i64> {
        let mut killed = Vec::new();
        for id in ids {
            if self.cursors.remove(id).is_some() {
                killed.push(*id);
            }
        }
        killed
    }

    pub fn len(&self) -> usize {
        self.cursors.len()
    }

    pub fn is_empty(&self) -> bool {
        self.cursors.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    #[test]
    fn walk_then_exhaust() {
        let mut map = CursorMap::new();
        let id = map.insert(
            "db",
            "c",
            vec![doc! {"_id": 1}, doc! {"_id": 2}, doc! {"_id": 3}],
        );
        let (first, done) = map.take(id, 2).unwrap();
        assert_eq!(first.len(), 2);
        assert!(!done);
        let (rest, done) = map.take(id, 2).unwrap();
        assert_eq!(rest.len(), 1);
        assert!(done);
        assert!(map.get(id).is_none());
    }

    #[test]
    fn killed_and_unknown_ids() {
        let mut map = CursorMap::new();
        let id = map.insert("db", "c", vec![doc! {"_id": 1}]);
        let killed = map.kill(&[id, 999]);
        assert_eq!(killed, vec![id]);
        assert_eq!(
            map.take(id, 10).unwrap_err().code,
            crate::error::CURSOR_NOT_FOUND
        );
        assert!(map.is_empty());
    }
}
