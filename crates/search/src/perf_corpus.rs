//! Deterministic `os_perf_v1` corpus (`T127`; FR-OS-1701; R8).
//!
//! The corpus is generated from a fixed LCG seed, so the same profile produces
//! byte-identical documents on every machine. `standard()` is the committed
//! reference shape — 2 indices × 5 M documents × 5 shards — and `small()`
//! keeps the same shape at a test-friendly size. `install()` writes **real**
//! segments through [`crate::index::document::build_segment`] and commits each
//! shard, so merge/snapshot/durability tests operate on the same storage the
//! daemon uses.
//!
//! The fixture is multi-segment on purpose: a one-segment shard cannot exercise
//! the merge policy, and `refresh` rebuilds one segment per shard.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{json, Value};
use uuid::Uuid;

use crate::error::SearchError;
use crate::index::document::build_segment;
use crate::index::{DocRecord, IndexEngine};
use crate::mapping::IndexMapping;
use crate::seg::SegmentReader;
use crate::store::{blocking, SegmentSet};

/// A deterministic corpus profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OsPerfProfile {
    /// The profile name committed in the benchmark artifact.
    pub name: &'static str,
    pub indices: usize,
    pub docs_per_index: usize,
    pub shards: u32,
    pub segments_per_shard: usize,
    pub seed: u64,
}

impl OsPerfProfile {
    /// The committed reference profile (`os_perf_v1`).
    pub fn standard() -> Self {
        Self {
            name: "os_perf_v1",
            indices: 2,
            docs_per_index: 5_000_000,
            shards: 5,
            segments_per_shard: 4,
            seed: 0x5eed_0f_0b_eef,
        }
    }

    /// The same shape at a size a test can install in a second.
    pub fn small() -> Self {
        Self {
            name: "os_perf_v1",
            indices: 2,
            docs_per_index: 500,
            shards: 5,
            segments_per_shard: 4,
            seed: 0x5eed_0f_0b_eef,
        }
    }

    /// A scaled profile that keeps the committed name and seed.
    pub fn scaled(docs_per_index: usize, segments_per_shard: usize) -> Self {
        Self {
            docs_per_index,
            segments_per_shard,
            ..Self::standard()
        }
    }

    pub fn index_name(&self, ordinal: usize) -> String {
        format!("os_perf_{ordinal}")
    }

    pub fn total_docs(&self) -> usize {
        self.indices.saturating_mul(self.docs_per_index)
    }
}

/// What one `install` wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorpusReport {
    pub profile: &'static str,
    pub indices: usize,
    pub shards: u64,
    pub documents: u64,
    pub segments: u64,
    pub bytes: u64,
}

/// An installed / installable corpus.
#[derive(Debug, Clone, Copy)]
pub struct OsPerfCorpus {
    pub profile: OsPerfProfile,
}

impl OsPerfCorpus {
    pub fn standard() -> Self {
        Self {
            profile: OsPerfProfile::standard(),
        }
    }

    pub fn small() -> Self {
        Self {
            profile: OsPerfProfile::small(),
        }
    }

    pub fn new(profile: OsPerfProfile) -> Self {
        Self { profile }
    }

    /// The mapping every corpus index carries.
    pub fn mapping(&self) -> IndexMapping {
        IndexMapping::from_json(&json!({
            "properties": {
                "title": {"type": "text"},
                "body": {"type": "text"},
                "tag": {"type": "keyword"},
                "n": {"type": "long"}
            }
        }))
        .expect("the corpus mapping is valid")
    }

    fn create_body(&self) -> Value {
        json!({
            "settings": {"number_of_shards": self.profile.shards},
            "mappings": {
                "properties": {
                    "title": {"type": "text"},
                    "body": {"type": "text"},
                    "tag": {"type": "keyword"},
                    "n": {"type": "long"}
                }
            }
        })
    }

    /// Build and commit the corpus into `engine`.
    ///
    /// The corpus bypasses the create-only single-shard rule through the same
    /// reload path a snapshot restore uses; it never invents a second store.
    pub async fn install(&self, engine: &IndexEngine) -> Result<CorpusReport, SearchError> {
        let profile = self.profile;
        let mapping = self.mapping();
        let registry = engine.registry.clone();
        let mut report = CorpusReport {
            profile: profile.name,
            indices: 0,
            shards: 0,
            documents: 0,
            segments: 0,
            bytes: 0,
        };
        for ordinal in 0..profile.indices {
            let name = profile.index_name(ordinal);
            let metadata = engine
                .create_index_from_snapshot(&name, &self.create_body())
                .await?;
            let handle = engine.index(&name)?;
            let mut docs = std::collections::BTreeMap::new();
            let mut next_seq_no = 0u64;
            let mut primary_term = 1u64;
            for shard in 0..profile.shards {
                let entry = handle
                    .shard_table()
                    .iter()
                    .find(|entry| entry.shard_id == shard)
                    .ok_or(SearchError::ShardUnavailable { shard })?;
                let store = Arc::clone(&entry.store);
                let index_uuid = metadata.uuid;
                let mut set = SegmentSet::new(0);
                for segment in 0..profile.segments_per_shard {
                    let rows = corpus_rows(&profile, ordinal, shard, segment);
                    if rows.is_empty() {
                        continue;
                    }
                    let segment_id = Uuid::new_v4();
                    let path = store.paths().segment_path(segment_id);
                    let mapping = mapping.clone();
                    let registry = registry.clone();
                    let build_rows = rows.clone();
                    for record in rows.values() {
                        next_seq_no = next_seq_no.max(record.seq_no + 1);
                        primary_term = primary_term.max(record.primary_term);
                    }
                    let reader = blocking::offload_result("os_perf_segment", move || {
                        let bytes =
                            build_segment(index_uuid, segment_id, &mapping, &registry, &build_rows)?;
                        blocking::write_atomic("os_perf_segment_write", &path, &bytes).map_err(
                            |error| SearchError::CorruptSegment {
                                section: "os_perf".into(),
                                detail: error.to_string(),
                            },
                        )?;
                        SegmentReader::open(&path).map_err(|error| SearchError::CorruptSegment {
                            section: "os_perf".into(),
                            detail: error.to_string(),
                        })
                    })
                    .await
                    .map_err(|error| SearchError::CorruptSegment {
                        section: "os_perf".into(),
                        detail: error.to_string(),
                    })??;
                    report.bytes += reader.metadata(0).bytes;
                    set.push(Arc::new(reader));
                    docs.extend(rows);
                }
                report.segments += set.len() as u64;
                report.shards += 1;
                report.documents += u64::from(set.num_docs());
                let commit_store = Arc::clone(&store);
                blocking::offload_result("os_perf_commit", move || {
                    commit_store.commit_generation(set, 0, 1)
                })
                .await
                .map_err(|error| SearchError::CorruptSegment {
                    section: "os_perf".into(),
                    detail: error.to_string(),
                })?
                .map_err(crate::index::store_error)?;
            }
            // The fixture is a real index: the document table must agree with
            // the committed segments, or by-query/CRUD paths would see nothing.
            *handle.docs.write() = docs;
            handle.next_seq_no.store(next_seq_no, std::sync::atomic::Ordering::SeqCst);
            handle
                .primary_term
                .store(primary_term, std::sync::atomic::Ordering::SeqCst);
            report.indices += 1;
        }
        Ok(report)
    }
}

/// Deterministic 64-bit LCG (Numerical Recipes constants).
struct Lcg(u64);

impl Lcg {
    fn next_u32(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) as u32
    }

    fn pick<'a>(&mut self, values: &'a [&'a str]) -> &'a str {
        values[(self.next_u32() as usize) % values.len()]
    }
}

const TITLES: &[&str] = &[
    "quarterly report",
    "release notes",
    "incident review",
    "capacity plan",
    "onboarding guide",
    "storage layout",
    "search benchmark",
    "durability study",
];
const WORDS: &[&str] = &[
    "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india",
    "juliet", "kilo", "lima", "mike", "november", "oscar", "papa",
];
const TAGS: &[&str] = &["red", "green", "blue", "amber", "violet", "cyan"];

/// The rows of one (index, shard, segment) of the corpus.
///
/// Document `d` belongs to shard `d % shards` and segment
/// `(d / shards) % segments_per_shard`, so every shard receives the same
/// deterministic stream regardless of its ordinal.
pub fn corpus_rows(
    profile: &OsPerfProfile,
    index_ordinal: usize,
    shard: u32,
    segment: usize,
) -> BTreeMap<String, DocRecord> {
    let mut rows = BTreeMap::new();
    let shards = u64::from(profile.shards.max(1));
    let segments = profile.segments_per_shard.max(1) as u64;
    let mut ordinal = u64::from(shard);
    let mut per_shard = 0u64;
    while ordinal < profile.docs_per_index as u64 {
        if per_shard % segments.max(1) == segment as u64 {
            let id = format!("doc-{ordinal:010}");
            let mut rng = Lcg(
                profile
                    .seed
                    .wrapping_add(ordinal.wrapping_mul(0x9e37_79b9_7f4a_7c15))
                    .wrapping_add((index_ordinal as u64).wrapping_mul(0x85eb_ca6b)),
            );
            let title = rng.pick(TITLES);
            let word_a = rng.pick(WORDS);
            let word_b = rng.pick(WORDS);
            let tag = rng.pick(TAGS);
            let n = (rng.next_u32() % 10_000) as i64;
            let source = json!({
                "title": title,
                "body": format!("{word_a} {word_b} {title}"),
                "tag": tag,
                "n": n,
            });
            rows.insert(
                id,
                DocRecord {
                    source: serde_json::to_vec(&source).expect("corpus source serializes"),
                    version: 1,
                    seq_no: ordinal,
                    primary_term: 1,
                    shard,
                },
            );
        }
        per_shard += 1;
        ordinal += shards;
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SearchOptions;
    use crate::SearchError;
    use spacestorage_storage::SyncMode;
    use spacestorage_types::ContainerCatalog;
    use std::sync::RwLock;
    use tempfile::TempDir;

    #[test]
    fn the_same_profile_generates_the_same_rows() {
        let profile = OsPerfProfile::scaled(60, 3);
        for shard in 0..profile.shards {
            for segment in 0..profile.segments_per_shard {
                let left = corpus_rows(&profile, 0, shard, segment);
                let right = corpus_rows(&profile, 0, shard, segment);
                assert_eq!(left, right, "shard {shard} segment {segment}");
            }
        }
        let total: usize = (0..profile.shards)
            .map(|shard| {
                (0..profile.segments_per_shard)
                    .map(|segment| corpus_rows(&profile, 0, shard, segment).len())
                    .sum::<usize>()
            })
            .sum();
        assert_eq!(total, profile.docs_per_index);
    }

    #[tokio::test]
    async fn install_writes_real_multi_segment_shards() {
        let dir = TempDir::new().unwrap();
        let engine = IndexEngine::open(
            SearchOptions::rooted_at(dir.path()),
            Arc::new(RwLock::new(ContainerCatalog::complete_product())),
            "perf",
            "node-1",
            SyncMode::Fdatasync,
        )
        .await
        .unwrap();
        let corpus = OsPerfCorpus::new(OsPerfProfile::scaled(100, 4));
        let report = corpus.install(&engine).await.unwrap();
        assert_eq!(report.indices, 2);
        assert_eq!(report.shards, 10);
        assert_eq!(report.documents, 200);
        assert_eq!(report.segments, 40);
        assert!(report.bytes > 0);

        let handle = engine.index("os_perf_0").unwrap();
        assert_eq!(handle.generation().len(), 20);
        let counted = engine
            .count("os_perf_0", &crate::query::SearchRequest::default())
            .unwrap();
        assert_eq!(counted, 100);
        // The search engine reads the installed segments, not an empty table.
        let request = crate::query::parse_search_request(
            "",
            &json!({"query": {"match_all": {}}, "size": 1}),
        )
        .unwrap();
        let response = engine.search("os_perf_0", &request).unwrap();
        assert_eq!(response.total.value, 100);
        assert!(matches!(
            engine.create_index("os_perf_0", &json!({})).await,
            Err(SearchError::IndexAlreadyExists { .. })
        ));
    }
}
