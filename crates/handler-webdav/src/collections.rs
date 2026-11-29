//! Collection view over the object layer (022 T022): namespace-root container
//! listing, `synthesized_prefix` collections from `/`-separated key prefixes,
//! zero-length `marker` objects, the `Depth` walk, and the 10 000-entry cap
//! (US1; FR-022/FR-025/FR-030/FR-034; research R9).
//!
//! Collections are **buckets/containers**; resources are **object keys**.
//! Intermediate collections are *synthesized* from `/`-separated key prefixes —
//! no empty-parent bookkeeping is required. `MKCOL` persists a zero-length
//! `marker` object whose key ends in `/` so an empty folder lists.

use std::collections::BTreeSet;

use crate::router::Depth;

/// Hidden system-container / control-key marker. Names beginning with `.` are
/// reserved and never listed (FR-025).
pub const HIDDEN_PREFIX: char = '.';

/// Default `PROPFIND Depth: infinity` entry cap (FR-030; overridable by
/// `protocols.webdav.propfind_cap`).
pub const DEFAULT_PROPFIND_CAP: usize = 10_000;

/// A synthesized or stored collection member: `(full key or prefix, is_collection)`.
pub type Member = (String, bool);

/// True when a container name is a hidden/reserved system container that MUST
/// NOT appear in any listing (`.`-prefixed, `__`-prefixed, or control keys).
pub fn is_hidden_container(name: &str) -> bool {
    name.starts_with(HIDDEN_PREFIX) || name.starts_with("__")
}

/// True when a raw object key is a hidden control key (`\0`-prefixed). The S3
/// `list_keys` facade already drops these; kept as a defensive filter.
pub fn is_hidden_key(key: &str) -> bool {
    key.starts_with('\0')
}

/// The marker-object key for an in-container collection at `key` (a zero-length
/// object whose key ends in `/`).
pub fn marker_key(key: &str) -> String {
    format!("{}/", key.trim_end_matches('/'))
}

/// Members visible under `prefix` at the given `Depth`.
///
/// * `Zero` → none (self only, handled by the caller).
/// * `One` → immediate children (synthesized collections + objects).
/// * `Infinity` → the whole subtree (every intermediate collection + object).
pub fn members(keys: &[String], prefix: &str, depth: Depth) -> Vec<Member> {
    match depth {
        Depth::Zero => Vec::new(),
        Depth::One => immediate(keys, prefix),
        Depth::Infinity => subtree(keys, prefix),
    }
}

fn immediate(keys: &[String], prefix: &str) -> Vec<Member> {
    let mut collections = BTreeSet::new();
    let mut objects = BTreeSet::new();
    for k in keys {
        if is_hidden_key(k) {
            continue;
        }
        let Some(rest) = k.strip_prefix(prefix) else {
            continue;
        };
        if rest.is_empty() {
            continue;
        }
        match rest.find('/') {
            Some(i) => {
                collections.insert(format!("{prefix}{}/", &rest[..i]));
            }
            None => {
                objects.insert(k.clone());
            }
        }
    }
    merge(collections, objects)
}

fn subtree(keys: &[String], prefix: &str) -> Vec<Member> {
    let mut collections = BTreeSet::new();
    let mut objects = BTreeSet::new();
    for k in keys {
        if is_hidden_key(k) {
            continue;
        }
        let Some(rest) = k.strip_prefix(prefix) else {
            continue;
        };
        if rest.is_empty() {
            continue;
        }
        let segs: Vec<&str> = rest.split('/').collect();
        let mut acc = prefix.to_string();
        for (i, seg) in segs.iter().enumerate() {
            let last = i + 1 == segs.len();
            if last {
                if seg.is_empty() {
                    // A key ending in `/` is a marker collection.
                    collections.insert(acc.clone());
                } else {
                    acc.push_str(seg);
                    objects.insert(acc.clone());
                }
            } else {
                acc.push_str(seg);
                acc.push('/');
                collections.insert(acc.clone());
            }
        }
    }
    merge(collections, objects)
}

fn merge(collections: BTreeSet<String>, objects: BTreeSet<String>) -> Vec<Member> {
    let mut out: Vec<Member> = Vec::with_capacity(collections.len() + objects.len());
    for c in collections {
        out.push((c, true));
    }
    for o in objects {
        out.push((o, false));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn depth_one_synthesizes_intermediate_collection() {
        let k = keys(&["a/b/c", "top.txt"]);
        let got = members(&k, "", Depth::One);
        assert!(got.contains(&("a/".to_string(), true)));
        assert!(got.contains(&("top.txt".to_string(), false)));
        assert!(!got.iter().any(|(n, _)| n == "a/b/c"));
    }

    #[test]
    fn depth_one_under_prefix() {
        let k = keys(&["a/b/c", "a/d"]);
        let got = members(&k, "a/", Depth::One);
        assert!(got.contains(&("a/b/".to_string(), true)));
        assert!(got.contains(&("a/d".to_string(), false)));
    }

    #[test]
    fn marker_key_lists_as_collection() {
        let k = keys(&["empty/"]);
        let got = members(&k, "", Depth::One);
        assert_eq!(got, vec![("empty/".to_string(), true)]);
    }

    #[test]
    fn depth_infinity_includes_whole_subtree() {
        let k = keys(&["a/b/c"]);
        let got = members(&k, "", Depth::Infinity);
        assert!(got.contains(&("a/".to_string(), true)));
        assert!(got.contains(&("a/b/".to_string(), true)));
        assert!(got.contains(&("a/b/c".to_string(), false)));
    }

    #[test]
    fn hidden_and_control_keys_excluded() {
        assert!(is_hidden_container(".webdav_locks"));
        assert!(!is_hidden_container("data"));
        let k = keys(&["\0opts", "x"]);
        let got = members(&k, "", Depth::One);
        assert_eq!(got, vec![("x".to_string(), false)]);
    }

    #[test]
    fn marker_key_helper() {
        assert_eq!(marker_key("empty"), "empty/");
        assert_eq!(marker_key("a/"), "a/");
    }
}
