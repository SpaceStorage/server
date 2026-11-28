#![cfg(feature = "complete-product")]
//! Out-of-scope-for-now probes (020 T149; FR-152 / SC-007).
//!
//! Every **Out-of-scope-for-now** row from `spec.md` is probed and MUST return an
//! explicit not-supported answer naming the capability: **0 silent successes**.
//! The in-place dimension/metric change row is additionally probed through the
//! **real** `update_collection_config` frozen-param path (a `010` transform
//! pointer), not only through the capability seam.

mod support;

use spacestorage_vector::capability::OUT_OF_SCOPE_PROBES;
use spacestorage_vector::model::named_vector::IndexKind;
use spacestorage_vector::VectorError;
use support::vector_live::EngineLab;

/// The ten Out-of-scope capabilities, transcribed independently from the
/// `spec.md` capability table so a silent table edit cannot make the probe pass.
const SPEC_OUT_OF_SCOPE: &[&str] = &[
    "GPU-accelerated ANN build/search",
    "io_uring / async-I/O storage backend",
    "Server-side embedding inference",
    "Edge / WASM / in-process FFI embedding surface",
    "Telemetry / anonymized analytics endpoint",
    "Storage quotas API",
    "gRPC vector API mirroring a foreign product's protobufs",
    "Byte-for-byte foreign product request/response schema",
    "A parallel vector type hierarchy / second type system",
    "In-place dimension/metric change or destructive re-indexing",
];

/// T149 (FR-152 / SC-007): every Out-of-scope row refuses, naming the capability,
/// with zero silent successes.
#[tokio::test]
async fn every_out_of_scope_probe_refuses_naming_the_capability() {
    let lab = EngineLab::boot().await;

    assert_eq!(SPEC_OUT_OF_SCOPE.len(), 10);
    let mut silent_successes = 0usize;
    for capability in SPEC_OUT_OF_SCOPE {
        match lab.engine.probe_capability(capability) {
            Ok(()) => silent_successes += 1,
            Err(err) => {
                assert_eq!(err.code(), "out_of_scope", "{capability}: {err:?}");
                assert!(
                    err.to_string().contains(capability),
                    "refusal must name the capability {capability:?}: {err}"
                );
            }
        }
    }
    assert_eq!(silent_successes, 0, "0 silent out-of-scope successes (SC-007)");

    // The probe table is exactly the spec's Out-of-scope row set (bijection), so a
    // capability cannot be dropped from either side without failing.
    let mut probed: Vec<&str> = OUT_OF_SCOPE_PROBES.iter().map(|p| p.capability).collect();
    let mut spec: Vec<&str> = SPEC_OUT_OF_SCOPE.to_vec();
    probed.sort_unstable();
    spec.sort_unstable();
    assert_eq!(probed, spec);

    // An unknown capability is also refused — never silently accepted.
    let unknown = lab.engine.probe_capability("quantum_ann_teleporter");
    assert_eq!(
        unknown.expect_err("unknown capability must be refused").code(),
        "out_of_scope"
    );
}

/// T149 (FR-004/FR-152): the in-place dimension/metric change is refused through
/// the real `update_collection_config` path with a `010` transform pointer.
#[tokio::test]
async fn in_place_dimension_and_metric_change_are_refused_with_a_transform_pointer() {
    let lab = EngineLab::boot().await;
    lab.create_dense("embeddings", "dense", 4, "cosine", "float32", IndexKind::Plain)
        .await;

    for (key, kind) in [("vector.dense.dimension", "dimension"), ("vector.dense.metric", "metric")] {
        let err = lab
            .set_config("embeddings", key, serde_json::json!(8))
            .expect_err("an in-place dim/metric change must be refused");
        match &err {
            VectorError::FieldChangeRefused { field, kind: got } => {
                assert_eq!(*got, kind, "{key}");
                assert_eq!(field, "dense", "{key}");
            }
            other => panic!("{key}: expected FieldChangeRefused, got {other:?}"),
        }
        let msg = err.to_string();
        assert!(msg.contains("010"), "{key}: transform pointer missing: {msg}");
        assert!(msg.contains("refused"), "{key}: {msg}");
    }
}
