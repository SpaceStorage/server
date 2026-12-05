//! Two-status vector capability table + artifact generator (020 T023; FR-011,
//! SC-010; [contracts/capability-table.md](../../../specs/020-vector-engine/contracts/capability-table.md)).
//!
//! Exactly two statuses — **Supported** and **Out-of-scope-for-now** — and no
//! Preview tier. Every row links a `conformance_ref` (test module/case for a
//! Supported row, probe for an Out-of-scope row). The generator renders the
//! human-readable `.md` and machine-readable `.json` artifacts; T155 wires the
//! artifact-producing command on top of this model.

use crate::error::VectorError;
use spacestorage_types::{
    DOCUMENT_INDEX_OPERATIONS, SEARCH_INDEX_OPERATIONS, TIMESERIES_OPERATIONS,
    TIMESERIES_SEGMENT_OPERATIONS, TypeDescriptor,
};
use std::path::Path;

/// The two statuses a capability row may carry (contract §1). No Preview tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapabilityStatus {
    /// A v1 compatibility promise; has dedicated conformance coverage.
    Supported,
    /// Explicitly refused with a not-supported answer naming the capability.
    OutOfScopeForNow,
}

impl CapabilityStatus {
    /// Stable machine token used in the JSON artifact.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Supported => "supported",
            Self::OutOfScopeForNow => "out_of_scope_for_now",
        }
    }

    /// Human label used in the markdown artifact.
    pub fn display(self) -> &'static str {
        match self {
            Self::Supported => "Supported",
            Self::OutOfScopeForNow => "Out-of-scope-for-now",
        }
    }
}

/// One capability row: the capability, its status, and the conformance
/// module/case that proves it (contract §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapabilityRow {
    pub capability: &'static str,
    pub status: CapabilityStatus,
    pub conformance_ref: &'static str,
}

impl CapabilityRow {
    /// The named refusal for an Out-of-scope row (FR-152), or `None` when the row
    /// is Supported.
    pub fn refusal(&self) -> Option<VectorError> {
        match self.status {
            CapabilityStatus::Supported => None,
            CapabilityStatus::OutOfScopeForNow => Some(VectorError::OutOfScope {
                capability: self.capability.to_string(),
            }),
        }
    }
}

const fn sup(capability: &'static str, conformance_ref: &'static str) -> CapabilityRow {
    CapabilityRow {
        capability,
        status: CapabilityStatus::Supported,
        conformance_ref,
    }
}

const fn oos(capability: &'static str, conformance_ref: &'static str) -> CapabilityRow {
    CapabilityRow {
        capability,
        status: CapabilityStatus::OutOfScopeForNow,
        conformance_ref,
    }
}

/// The vector capability table (spec §"Vector capability profile" + FR-152).
/// Rows are ordered Supported-then-Out-of-scope and grouped by the spec's
/// capability family.
pub const VECTOR_CAPABILITY_TABLE: &[CapabilityRow] = &[
    // Vector kinds.
    sup("Dense vector", "vector_nearest"),
    sup(
        "Named vectors (several per collection/point)",
        "vector_nearest",
    ),
    sup("Batch forms", "vector_nearest"),
    sup("Sparse vector (inverted index)", "vector_nearest"),
    sup("Multi-dense / multivector (MaxSim)", "vector_nearest"),
    // Distance metrics and datatypes.
    sup(
        "Distance metrics cosine/euclid/dot/manhattan (+l2/inner_product/l1)",
        "vector_nearest",
    ),
    sup("Cosine preprocessing / normalization", "vector_nearest"),
    sup("Datatypes float32, float16, uint8", "vector_nearest"),
    sup("Quantized packed datatypes", "vector_observability"),
    sup("Dimension/size limits 1..65536", "vector_nearest"),
    // ANN indexes.
    sup("Plain / brute-force exact search", "vector_nearest"),
    sup("HNSW", "vector_nearest"),
    sup("Sparse inverted index", "vector_nearest"),
    sup("On-disk / mmap / chunked variants", "vector_durability"),
    sup("KD-tree / ScaNN as ANN primitives", "vector_nearest"),
    // Quantization.
    sup("Scalar int8 quantization", "vector_observability"),
    sup("Product quantization", "vector_observability"),
    sup("Binary quantization", "vector_observability"),
    sup(
        "Packed / TurboQuant-style quantization",
        "vector_observability",
    ),
    sup(
        "Search-time rescore / oversampling / ignore",
        "vector_observability",
    ),
    // Payload indexes.
    sup(
        "Payload indexes keyword/integer/float/bool/uuid/null/datetime",
        "vector_filter",
    ),
    sup("geo payload index", "vector_filter"),
    sup("full-text / BM25 payload index", "vector_query_api"),
    sup("facet payload index", "vector_filter"),
    // Filter model.
    sup("must / should / must_not / min_should", "vector_filter"),
    sup(
        "match (value/text/text-any/phrase/prefix/substring/any/except)",
        "vector_filter",
    ),
    sup(
        "range, values_count, is_empty/is_null, has_id, has_vector, nested, slice",
        "vector_filter",
    ),
    sup("geo_bounding_box / radius / polygon", "vector_filter"),
    // Query operations.
    sup(
        "nearest search, scroll, count, retrieve, facet",
        "vector_nearest",
    ),
    sup(
        "recommend (average-vector / best-score / sum-scores)",
        "vector_query_api",
    ),
    sup("discover, context", "vector_query_api"),
    sup("hybrid fusion (RRF, DBSF)", "vector_query_api"),
    sup("sample, order_by, formula", "vector_query_api"),
    sup(
        "MMR, relevance feedback, text/BM25 query",
        "vector_query_api",
    ),
    sup("search-matrix (pairs/offsets)", "vector_query_api"),
    sup("grouped search/query, batch", "vector_query_api"),
    // Collection management, lifecycle, distribution, persistence.
    sup(
        "Per-collection config (vector/hnsw/optimizer/WAL/quantization/strict/sparse)",
        "vector_collection_mgmt",
    ),
    sup("Aliases", "vector_collection_mgmt"),
    sup(
        "Optimizers (indexing/memmap/deleted thresholds, segment count/size, vacuum)",
        "vector_collection_mgmt",
    ),
    sup(
        "Point lifecycle (upsert/delete/update vectors/payload/batch)",
        "vector_lifecycle",
    ),
    sup(
        "Point versions + optimistic concurrency",
        "vector_lifecycle",
    ),
    sup("Write ordering weak/medium/strong", "vector_lifecycle"),
    sup(
        "Collection snapshot / full-storage snapshot",
        "vector_collection_mgmt",
    ),
    sup(
        "Sharding (shard number, method auto/custom, shard keys)",
        "vector_distributed",
    ),
    sup(
        "Replication factor + write consistency",
        "vector_distributed",
    ),
    sup(
        "Read consistency (majority/quorum/all)",
        "vector_distributed",
    ),
    sup("Shard transfer, resharding", "vector_distributed"),
    sup(
        "Durable WAL for point/vector mutations + crash recovery",
        "vector_durability",
    ),
    sup("mmap option", "vector_durability"),
    sup(
        "HNSW/graph metrics, recall/quality gates",
        "vector_observability",
    ),
    // Mandatory protocol surfaces.
    sup(
        "Elasticsearch kNN (_knn_search / _search {\"knn\"})",
        "vector_protocols",
    ),
    sup("Redis SS.* command family", "vector_protocols"),
    sup(
        "Native pgvector-style PostgreSQL surface",
        "vector_protocols",
    ),
    sup(
        "Generic vector TypeOp (S3/WebDAV/Cassandra/ClickHouse)",
        "vector_protocols",
    ),
    // Explicitly out-of-scope (FR-152).
    oos("GPU-accelerated ANN build/search", "vector_out_of_scope"),
    oos(
        "io_uring / async-I/O storage backend",
        "vector_out_of_scope",
    ),
    oos("Server-side embedding inference", "vector_out_of_scope"),
    oos(
        "Edge / WASM / in-process FFI embedding surface",
        "vector_out_of_scope",
    ),
    oos(
        "Telemetry / anonymized analytics endpoint",
        "vector_out_of_scope",
    ),
    oos("Storage quotas API", "vector_out_of_scope"),
    oos(
        "gRPC vector API mirroring a foreign product's protobufs",
        "vector_out_of_scope",
    ),
    oos(
        "Byte-for-byte foreign product request/response schema",
        "vector_out_of_scope",
    ),
    oos(
        "A parallel vector type hierarchy / second type system",
        "vector_out_of_scope",
    ),
    oos(
        "In-place dimension/metric change or destructive re-indexing",
        "vector_out_of_scope",
    ),
];

/// Rows with the given status.
pub fn rows_with_status(status: CapabilityStatus) -> impl Iterator<Item = &'static CapabilityRow> {
    VECTOR_CAPABILITY_TABLE
        .iter()
        .filter(move |r| r.status == status)
}

/// The number of Out-of-scope-for-now rows (must equal the spec's explicit list).
pub fn out_of_scope_count() -> usize {
    rows_with_status(CapabilityStatus::OutOfScopeForNow).count()
}

/// Render the human-readable markdown artifact (`vector-capability-table.md`).
pub fn render_markdown(rows: &[CapabilityRow]) -> String {
    let mut out = String::new();
    out.push_str("# Vector capability table (020)\n\n");
    out.push_str("Two statuses, no Preview tier. Generated from the spec capability table and conformance results.\n\n");
    out.push_str("| Capability | Status | Conformance |\n|---|---|---|\n");
    for row in rows {
        out.push_str(&format!(
            "| {} | {} | `{}` |\n",
            row.capability,
            row.status.display(),
            row.conformance_ref
        ));
    }
    out
}

/// Render the machine-readable JSON artifact (`vector-capability-table.json`),
/// without a JSON dependency (deterministic, escaped). Every Out-of-scope row
/// additionally carries a non-null `probe` slug linking its conformance probe
/// (FR-152; T156).
pub fn render_json(rows: &[CapabilityRow]) -> String {
    let mut out = String::from(
        "{\n  \"statuses\": [\"supported\", \"out_of_scope_for_now\"],\n  \"rows\": [\n",
    );
    for (i, row) in rows.iter().enumerate() {
        let comma = if i + 1 == rows.len() { "" } else { "," };
        let probe = match row.status {
            CapabilityStatus::Supported => "null".to_string(),
            CapabilityStatus::OutOfScopeForNow => format!(
                "\"{}\"",
                json_escape(probe_slug_for(row.capability).unwrap_or(row.capability))
            ),
        };
        out.push_str(&format!(
            "    {{\"capability\": \"{}\", \"status\": \"{}\", \"conformance_ref\": \"{}\", \"probe\": {}}}{}\n",
            json_escape(row.capability),
            row.status.as_str(),
            json_escape(row.conformance_ref),
            probe,
            comma
        ));
    }
    out.push_str("  ]\n}\n");
    out
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Out-of-scope probes (T149; FR-152 / SC-007)
// ---------------------------------------------------------------------------

/// One Out-of-scope-for-now probe: the capability it names and a representative
/// request that MUST be refused with an explicit not-supported answer (FR-152).
/// There is no probe that may silently succeed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutOfScopeProbe {
    /// The capability string; byte-identical to the matching capability-table row.
    pub capability: &'static str,
    /// A stable machine slug, emitted as the JSON row's `probe` field (T156).
    pub slug: &'static str,
    /// A representative request that names the capability.
    pub request: &'static str,
}

/// Every Out-of-scope-for-now probe — one per spec out-of-scope row (FR-152).
/// The `capability` strings are byte-identical to the Out-of-scope rows of
/// [`VECTOR_CAPABILITY_TABLE`]; `capability.rs`'s tests enforce that bijection.
pub const OUT_OF_SCOPE_PROBES: &[OutOfScopeProbe] = &[
    OutOfScopeProbe {
        capability: "GPU-accelerated ANN build/search",
        slug: "gpu_ann",
        request: "build or search an ANN index on a GPU",
    },
    OutOfScopeProbe {
        capability: "io_uring / async-I/O storage backend",
        slug: "io_uring_backend",
        request: "switch the storage backend to io_uring / async I/O",
    },
    OutOfScopeProbe {
        capability: "Server-side embedding inference",
        slug: "embedding_inference",
        request: "embed a document/image/object into a vector server-side",
    },
    OutOfScopeProbe {
        capability: "Edge / WASM / in-process FFI embedding surface",
        slug: "edge_wasm_ffi",
        request: "reach the engine through a WASM / in-process FFI embedding API",
    },
    OutOfScopeProbe {
        capability: "Telemetry / anonymized analytics endpoint",
        slug: "telemetry_endpoint",
        request: "enable the telemetry / anonymized analytics endpoint",
    },
    OutOfScopeProbe {
        capability: "Storage quotas API",
        slug: "storage_quotas",
        request: "set a storage quota through a vector API",
    },
    OutOfScopeProbe {
        capability: "gRPC vector API mirroring a foreign product's protobufs",
        slug: "grpc_mirror",
        request: "serve a gRPC vector API mirroring a foreign product's protobufs",
    },
    OutOfScopeProbe {
        capability: "Byte-for-byte foreign product request/response schema",
        slug: "foreign_wire_schema",
        request: "accept/emit a byte-for-byte foreign product request/response schema",
    },
    OutOfScopeProbe {
        capability: "A parallel vector type hierarchy / second type system",
        slug: "parallel_type_hierarchy",
        request: "register a parallel vector type hierarchy / a second type system",
    },
    OutOfScopeProbe {
        capability: "In-place dimension/metric change or destructive re-indexing",
        slug: "inplace_dim_metric_change",
        request: "change a vector's dimension/metric in place or destructively re-index",
    },
];

/// The probe slug for a capability, if it is a known Out-of-scope capability.
pub fn probe_slug_for(capability: &str) -> Option<&'static str> {
    OUT_OF_SCOPE_PROBES
        .iter()
        .find(|p| p.capability == capability)
        .map(|p| p.slug)
}

/// The probe for a capability, if it is a known Out-of-scope capability.
pub fn probe_for(capability: &str) -> Option<&'static OutOfScopeProbe> {
    OUT_OF_SCOPE_PROBES
        .iter()
        .find(|p| p.capability == capability)
}

/// Probe a capability. The engine provides **none** of the Out-of-scope-for-now
/// capabilities, so this **always** refuses with a named `OutOfScope` answer
/// (FR-152/SC-007): there is no silent success, and even an unknown capability
/// is refused rather than silently accepted.
pub fn request_capability(capability: &str) -> Result<(), VectorError> {
    Err(VectorError::OutOfScope {
        capability: capability.to_string(),
    })
}

// ---------------------------------------------------------------------------
// Descriptor honesty (T151; FR-153 / `003` FR-049)
// ---------------------------------------------------------------------------

/// A known ANN primitive's allowed operation and parameter sets (020 FR-008).
struct AnnSpec {
    kind: &'static str,
    operations: &'static [&'static str],
    params: &'static [&'static str],
}

/// The known ANN primitives, byte-identical to the metadata in
/// `spacestorage_types::l0::ann_descriptor_for`. A descriptor that claims an ANN
/// operation/parameter outside these sets overstates a capability (FR-153).
const KNOWN_ANN_SPECS: &[AnnSpec] = &[
    AnnSpec {
        kind: "vector",
        operations: &["encode", "decode", "metric"],
        params: &["dims", "metric", "datatype"],
    },
    AnnSpec {
        kind: "kd_tree",
        operations: &["build", "search", "insert"],
        params: &["bucket_size"],
    },
    AnnSpec {
        kind: "hnsw",
        operations: &["build", "search", "insert"],
        params: &[
            "m",
            "ef_construct",
            "full_scan_threshold",
            "max_indexing_threads",
            "on_disk",
            "payload_m",
        ],
    },
    AnnSpec {
        kind: "scann",
        operations: &["build", "search"],
        params: &["num_leaves", "num_leaves_to_search", "reorder_k"],
    },
];

/// The registered top-level operation set a descriptor of `name` may carry. Any
/// operation outside it overstates the type (FR-153).
///
/// The `timeseries` arms read the registered sets straight out of
/// `spacestorage_types::timeseries_inventory` rather than restating them, so the
/// honesty table can never drift from the descriptors it audits (`021` FR-113).
fn known_top_level_operations(name: &str) -> &'static [&'static str] {
    match name {
        "vector_collection" | "vector_search" => &["nearest", "filtered_knn", "knn"],
        "hyperloglog" => &["add", "count", "merge", "clear"],
        "timeseries" => TIMESERIES_OPERATIONS,
        "timeseries_segment" => TIMESERIES_SEGMENT_OPERATIONS,
        // `023` search extension (`003` FR-045–FR-049 path): the declared sets
        // live in `types::search_inventory`, so the audit reads the same
        // constants the descriptors are built from instead of a copy.
        "search_index" => SEARCH_INDEX_OPERATIONS,
        "document_index" => DOCUMENT_INDEX_OPERATIONS,
        // `024` Cassandra extension: the declared sets live in
        // `types::cassandra_inventory`, so the audit reads the same constants
        // the `cassandra_keyspace`/`cassandra_table` descriptors are built from.
        "cassandra_keyspace" => spacestorage_types::cassandra_inventory::CASSANDRA_KEYSPACE_OPERATIONS,
        "cassandra_table" => spacestorage_types::cassandra_inventory::CASSANDRA_TABLE_OPERATIONS,
        _ => &[],
    }
}

/// Why a catalog/descriptor entry is dishonest (FR-153) — an empty result means
/// the descriptor is honest. An entry that overstates an operation, an ANN
/// primitive, an ANN operation/parameter, or a standard error is reported.
pub fn descriptor_honesty_violations(desc: &TypeDescriptor) -> Vec<String> {
    let mut out = Vec::new();

    // Top-level operations must be within this type's registered set (empty for
    // every baseline descriptor — the `017`/020 extension-isolation rule).
    let allowed = known_top_level_operations(&desc.name);
    for op in &desc.operations {
        if !allowed.contains(op) {
            out.push(format!(
                "descriptor {} overstates operation {:?} (not in its registered set)",
                desc.name, op
            ));
        }
    }

    // An ANN descriptor may only ride a known ANN primitive, and must agree with
    // that primitive's kind and allowed operations/params.
    if let Some(ann) = &desc.ann {
        match KNOWN_ANN_SPECS.iter().find(|s| s.kind == desc.name) {
            None => out.push(format!(
                "descriptor {} carries an ANN descriptor but is not a known ANN primitive",
                desc.name
            )),
            Some(spec) => {
                if ann.kind != desc.name {
                    out.push(format!(
                        "descriptor {} carries an ANN descriptor of kind {:?}",
                        desc.name, ann.kind
                    ));
                }
                for op in &ann.operations {
                    if !spec.operations.contains(op) {
                        out.push(format!(
                            "descriptor {} overstates ANN operation {:?} for kind {}",
                            desc.name, op, spec.kind
                        ));
                    }
                }
                for param in &ann.params {
                    if !spec.params.contains(param) {
                        out.push(format!(
                            "descriptor {} overstates ANN parameter {:?} for kind {}",
                            desc.name, param, spec.kind
                        ));
                    }
                }
            }
        }
    }

    // Only HyperLogLog publishes a documented standard error.
    if desc.standard_error.is_some() && desc.name != "hyperloglog" {
        out.push(format!(
            "descriptor {} carries a standard_error but is not HyperLogLog",
            desc.name
        ));
    }

    out
}

// ---------------------------------------------------------------------------
// Artifact generator (T155; FR-011 / SC-010)
// ---------------------------------------------------------------------------

/// The committed human-readable artifact path, relative to the workspace root.
pub const CAPABILITY_TABLE_MD: &str =
    "specs/020-vector-engine/artifacts/vector-capability-table.md";
/// The committed machine-readable artifact path, relative to the workspace root.
pub const CAPABILITY_TABLE_JSON: &str =
    "specs/020-vector-engine/artifacts/vector-capability-table.json";

/// Write both capability-table artifacts under `root` (the workspace root): the
/// human `.md` and the machine `.json`, from the spec table + this model
/// (FR-011; T155). Missing directories are created.
pub fn write_artifacts(root: &Path) -> std::io::Result<()> {
    let md_path = root.join(CAPABILITY_TABLE_MD);
    if let Some(parent) = md_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&md_path, render_markdown(VECTOR_CAPABILITY_TABLE))?;
    std::fs::write(
        root.join(CAPABILITY_TABLE_JSON),
        render_json(VECTOR_CAPABILITY_TABLE),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exactly_two_statuses_and_no_preview_tier() {
        assert_eq!(CapabilityStatus::Supported.as_str(), "supported");
        assert_eq!(
            CapabilityStatus::OutOfScopeForNow.as_str(),
            "out_of_scope_for_now"
        );
        assert_eq!(CapabilityStatus::Supported.display(), "Supported");
        assert_eq!(
            CapabilityStatus::OutOfScopeForNow.display(),
            "Out-of-scope-for-now"
        );
    }

    #[test]
    fn every_row_links_a_conformance_ref_and_oos_rows_have_ten_probes() {
        for row in VECTOR_CAPABILITY_TABLE {
            assert!(!row.capability.is_empty());
            assert!(!row.conformance_ref.is_empty(), "{} ref", row.capability);
        }
        assert_eq!(out_of_scope_count(), 10);
        for row in rows_with_status(CapabilityStatus::OutOfScopeForNow) {
            let err = row.refusal().expect("oos refusal");
            let msg = err.to_string();
            assert!(msg.contains("out_of_scope"), "{msg}");
            for word in row.capability.split(|c: char| !c.is_alphanumeric()) {
                if word.len() > 3 {
                    assert!(msg.contains(word), "{msg} missing {word:?}");
                    break;
                }
            }
        }
        for row in rows_with_status(CapabilityStatus::Supported) {
            assert!(row.refusal().is_none());
        }
    }

    #[test]
    fn generator_skeleton_renders_both_artifacts() {
        let md = render_markdown(VECTOR_CAPABILITY_TABLE);
        assert!(md.contains("# Vector capability table"));
        assert!(md.contains("| Capability | Status | Conformance |"));
        assert!(md.contains("GPU-accelerated ANN build/search"));

        let json = render_json(VECTOR_CAPABILITY_TABLE);
        assert!(json.contains("\"statuses\": [\"supported\", \"out_of_scope_for_now\"]"));
        assert!(json.contains("\"capability\": \"Dense vector\""));
        // Must be parseable as JSON.
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        assert_eq!(
            parsed["rows"].as_array().unwrap().len(),
            VECTOR_CAPABILITY_TABLE.len()
        );
    }

    /// T149 (FR-152/SC-007): one probe per Out-of-scope row, a stable slug, and a
    /// refusal that always names the capability — never a silent success.
    #[test]
    fn probes_cover_every_out_of_scope_row_and_never_succeed_silently() {
        assert_eq!(OUT_OF_SCOPE_PROBES.len(), 10);
        let mut oos: Vec<&str> = rows_with_status(CapabilityStatus::OutOfScopeForNow)
            .map(|r| r.capability)
            .collect();
        let mut probed: Vec<&str> = OUT_OF_SCOPE_PROBES.iter().map(|p| p.capability).collect();
        oos.sort_unstable();
        probed.sort_unstable();
        assert_eq!(
            probed, oos,
            "probe table must be exactly the Out-of-scope rows"
        );

        for probe in OUT_OF_SCOPE_PROBES {
            assert!(!probe.slug.is_empty(), "{probe:?}");
            assert!(!probe.request.is_empty(), "{probe:?}");
            assert_eq!(probe_slug_for(probe.capability), Some(probe.slug));
            let err = request_capability(probe.capability)
                .expect_err("an out-of-scope capability must never satisfy a probe");
            assert_eq!(err.code(), "out_of_scope", "{err:?}");
            assert!(err.to_string().contains(probe.capability), "{err}");
        }

        // Even an unknown capability is refused — no silent success anywhere.
        assert!(request_capability("some_unknown_capability").is_err());
        assert_eq!(
            request_capability("some_unknown_capability")
                .unwrap_err()
                .code(),
            "out_of_scope"
        );
    }

    /// T151 (FR-153): every real complete-product descriptor is honest, and a
    /// descriptor that overstates an operation, ANN op/param, or kind fails.
    #[test]
    fn descriptor_honesty_accepts_real_descriptors_and_rejects_overstatements() {
        use spacestorage_types::{AnnDescriptor, TypeCatalog};

        let catalog = TypeCatalog::complete_product();
        for name in catalog.names() {
            let desc = catalog.get(&name).expect("registered descriptor");
            let violations = descriptor_honesty_violations(desc);
            assert!(violations.is_empty(), "{name}: {violations:?}");
        }

        // A top-level operation outside the registered set is dishonest.
        let mut overstated = catalog.get("vector_collection").unwrap().clone();
        overstated.operations.push("gpu_ann");
        assert!(!descriptor_honesty_violations(&overstated).is_empty());

        // An ANN descriptor with an operation the kind does not have is dishonest.
        let mut bad_ann = catalog.get("hnsw").unwrap().clone();
        bad_ann.ann = Some(AnnDescriptor {
            kind: "hnsw",
            operations: vec!["encode"],
            params: vec!["m"],
        });
        assert!(!descriptor_honesty_violations(&bad_ann).is_empty());

        // An ANN descriptor on a non-ANN type is dishonest.
        let mut alien_ann = catalog.get("vector_collection").unwrap().clone();
        alien_ann.ann = Some(AnnDescriptor {
            kind: "vector",
            operations: vec!["metric"],
            params: vec!["dims"],
        });
        assert!(!descriptor_honesty_violations(&alien_ann).is_empty());

        // A baseline descriptor carrying a standard error is dishonest.
        let mut bad_err = catalog.get("hnsw").unwrap().clone();
        bad_err.standard_error = Some("1.04/sqrt(2^precision)");
        assert!(!descriptor_honesty_violations(&bad_err).is_empty());
    }

    /// T155 (FR-011): the generator writes both artifacts and they round-trip.
    #[test]
    fn generator_writes_both_artifacts() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_artifacts(dir.path()).expect("write artifacts");
        let md = std::fs::read_to_string(dir.path().join(CAPABILITY_TABLE_MD)).expect("md");
        let json = std::fs::read_to_string(dir.path().join(CAPABILITY_TABLE_JSON)).expect("json");
        assert_eq!(md, render_markdown(VECTOR_CAPABILITY_TABLE));
        assert_eq!(json, render_json(VECTOR_CAPABILITY_TABLE));
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        assert_eq!(
            parsed["rows"].as_array().unwrap().len(),
            VECTOR_CAPABILITY_TABLE.len()
        );
        // Every Out-of-scope row carries its probe slug; Supported rows carry null.
        let rows = parsed["rows"].as_array().unwrap();
        for row in rows {
            if row["status"] == "out_of_scope_for_now" {
                assert!(row["probe"].is_string(), "{row}");
            } else {
                assert!(row["probe"].is_null(), "{row}");
            }
        }
    }
}
