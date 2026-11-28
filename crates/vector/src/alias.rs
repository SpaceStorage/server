//! Atomic alias registry over `arc-swap` (020 T066; FR-092).
//!
//! An alias addresses a collection by a stable name. Repointing replaces the
//! whole alias map **atomically** (`arc-swap`), so a concurrent reader observes
//! either the previous or the new target — never a missing alias (US3.3). The
//! registry only maps names; the engine validates that a resolved target still
//! exists, so an alias to a deleted collection fails with a named error and is
//! never silently retargeted.

use arc_swap::ArcSwap;
use std::collections::BTreeMap;
use std::sync::Arc;

type AliasKey = (String, String);

/// One alias binding, with its namespace (used by full-storage snapshots).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AliasEntry {
    pub namespace: String,
    pub alias: String,
    pub collection: String,
}

/// A namespace-scoped alias registry with atomic repoint (FR-092).
pub struct AliasRegistry {
    map: ArcSwap<BTreeMap<AliasKey, String>>,
}

impl Default for AliasRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl AliasRegistry {
    pub fn new() -> Self {
        Self {
            map: ArcSwap::from_pointee(BTreeMap::new()),
        }
    }

    /// Atomically bind `alias → collection`, returning the previous target when
    /// the alias existed. Readers never observe a missing alias (US3.3).
    pub fn set(&self, namespace: &str, alias: &str, collection: &str) -> Option<String> {
        let key = (namespace.to_string(), alias.to_string());
        let mut previous = None;
        self.map.rcu(|current| {
            let mut next = (**current).clone();
            previous = next.insert(key.clone(), collection.to_string());
            next
        });
        previous
    }

    /// The collection an alias resolves to, if bound.
    pub fn resolve(&self, namespace: &str, alias: &str) -> Option<String> {
        self.map
            .load()
            .get(&(namespace.to_string(), alias.to_string()))
            .cloned()
    }

    /// Remove an alias binding, reporting whether it existed.
    pub fn remove(&self, namespace: &str, alias: &str) -> bool {
        let key = (namespace.to_string(), alias.to_string());
        let mut existed = false;
        self.map.rcu(|current| {
            let mut next = (**current).clone();
            existed = next.remove(&key).is_some();
            next
        });
        existed
    }

    /// A consistent snapshot of every alias binding (FR-093).
    pub fn entries(&self) -> Vec<AliasEntry> {
        self.map
            .load()
            .iter()
            .map(|((namespace, alias), collection)| AliasEntry {
                namespace: namespace.clone(),
                alias: alias.clone(),
                collection: collection.clone(),
            })
            .collect()
    }

    /// Replace the whole registry from a snapshot's alias list (FR-093).
    pub fn restore(&self, entries: &[AliasEntry]) {
        let mut map = BTreeMap::new();
        for entry in entries {
            map.insert(
                (entry.namespace.clone(), entry.alias.clone()),
                entry.collection.clone(),
            );
        }
        self.map.store(Arc::new(map));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_resolve_and_remove() {
        let reg = AliasRegistry::new();
        assert_eq!(reg.set("ns", "products", "a"), None);
        assert_eq!(reg.resolve("ns", "products"), Some("a".into()));
        assert_eq!(reg.set("ns", "products", "b"), Some("a".into()));
        assert_eq!(reg.resolve("ns", "products"), Some("b".into()));
        assert!(reg.remove("ns", "products"));
        assert_eq!(reg.resolve("ns", "products"), None);
    }

    /// A concurrent reader never observes a missing alias through a repoint loop.
    #[test]
    fn repoint_is_window_free_under_a_concurrent_reader() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;

        let reg = Arc::new(AliasRegistry::new());
        reg.set("ns", "products", "a");
        let stop = Arc::new(AtomicBool::new(false));
        let missing = Arc::new(AtomicUsize::new(0));

        let reader = {
            let reg = Arc::clone(&reg);
            let stop = Arc::clone(&stop);
            let missing = Arc::clone(&missing);
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    if reg.resolve("ns", "products").is_none() {
                        missing.fetch_add(1, Ordering::Relaxed);
                    }
                }
            })
        };

        for _ in 0..5_000 {
            reg.set("ns", "products", "b");
            reg.set("ns", "products", "a");
        }
        stop.store(true, Ordering::Relaxed);
        reader.join().unwrap();
        assert_eq!(missing.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn entries_and_restore_round_trip() {
        let reg = AliasRegistry::new();
        reg.set("ns", "a1", "c1");
        reg.set("ns2", "a2", "c2");
        let mut entries = reg.entries();
        entries.sort_by(|x, y| x.alias.cmp(&y.alias));

        let other = AliasRegistry::new();
        other.restore(&entries);
        assert_eq!(other.resolve("ns", "a1"), Some("c1".into()));
        assert_eq!(other.resolve("ns2", "a2"), Some("c2".into()));
    }
}
