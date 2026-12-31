//! `023` T233: the regression fence (`FR-OS-006`, `FR-OS-012`, `SC-014`).
//!
//! The first binary and every earlier increment are the floor this feature must
//! not lower. The fence is a real assertion, not a comment:
//!
//! - each suite's test sources are fingerprinted byte-for-byte (FNV-1a 64 over
//!   the file bytes); a changed, added or missing file fails naming the **suite**
//!   and the file;
//! - the committed command list in
//!   `specs/023-opensearch/artifacts/regression-fence.md` must contain exactly
//!   the runnable command this fence derives from those same file lists, so the
//!   doc and the assertion cannot drift apart.
//!
//! The suites are `017` Redis, `019` S3, `020` vector, `021` time series, the
//! Prometheus hander and the first binary. Re-pinning a hash is a deliberate act:
//! it means the corresponding suite changed, and the change must be justified in
//! the same review as this file.
//!
//! ```text
//! cargo test -p spacestorage-conformance --features complete-product \
//!     --test os_regression_fence
//! ```

#![cfg(feature = "opensearch")]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

struct Suite {
    /// The name used in failure messages and in the artifact.
    id: &'static str,
    /// Every `tests/<prefix>*.rs` is part of the suite (empty = explicit list).
    glob_prefix: &'static str,
    /// `(file name, FNV-1a 64 of the bytes)`.
    files: &'static [(&'static str, u64)],
}

const SUITES: &[Suite] = &[
    Suite {
        id: "first-binary",
        glob_prefix: "",
        files: &[
            ("_smoke_boot.rs", 0x3695_f134_7661_3074),
            ("first_binary.rs", 0x55b7_dd52_1373_50c4),
            ("compat_handlers_complete.rs", 0x522a_aadd_b281_1461),
            // 031 cluster safety limits: S3 harness propagates profile and
            // request/timeout ceilings; ClickHouse lab frames/HTTP carry
            // explicit demo/demo credentials (FR-017 fail-closed auth).
            // Phase 14: in-process S3/WebDAV labs call `with_suite_a_demo_auth`
            // and copy `allow_demo_auth`; the shipped daemon does not.
            ("compat_wire_handlers_complete.rs", 0x2ded_94bb_8f06_cfb6),
        ],
    },
    Suite {
        id: "017-redis",
        glob_prefix: "redis_",
        files: &[
            ("redis_binary_safety.rs", 0x4c66_ba10_8372_b515),
            ("redis_bitmap_hll.rs", 0x0773_0b0a_bd23_4c1d),
            ("redis_capability_walk.rs", 0xb0c5_adcb_2afb_41fa),
            ("redis_collections.rs", 0x6de7_0215_9e0c_8820),
            ("redis_info.rs", 0x0449_7026_c9b1_fa67),
            ("redis_limits.rs", 0x690d_b82d_1f67_06b8),
            ("redis_not_supported.rs", 0xc8a2_311a_a857_17d4),
            ("redis_quickstart.rs", 0xd359_96f1_8ef0_5f7c),
            ("redis_streams.rs", 0x9dcf_3ac7_446c_781b),
            ("redis_txn_pubsub.rs", 0x46f3_1cc6_3e31_609e),
        ],
    },
    Suite {
        id: "019-s3",
        glob_prefix: "dialect_s3_",
        files: &[
            ("dialect_s3_auth_foundation.rs", 0xcb6f_a7ca_4884_b1fc),
            ("dialect_s3_isolation.rs", 0x38d9_1f81_c496_6947),
            ("dialect_s3_limits.rs", 0xa839_98f2_b1b8_19e1),
            ("dialect_s3_multipart.rs", 0x65ba_6b8a_1602_1f61),
            ("dialect_s3_ops.rs", 0x4913_0da4_727b_127b),
            ("dialect_s3_perf.rs", 0x3edf_c5ad_f6cf_5ac9),
            ("dialect_s3_query_options.rs", 0x0792_8979_b813_39bb),
            ("dialect_s3_semantics.rs", 0x2290_0e8f_0e19_a92d),
            ("dialect_s3_sigv4.rs", 0x04e4_8310_c3f3_bf28),
            ("dialect_s3_unsupported.rs", 0x06c9_051f_c96b_1aae),
            ("s3_matrix_audit.rs", 0x2ed7_f52b_808f_e6d1),
            ("release_profile_s3.rs", 0x4cd8_60e7_5e48_a98d),
        ],
    },
    Suite {
        id: "020-vector",
        glob_prefix: "vector_",
        files: &[
            ("vector_ceilings.rs", 0xa1ba_da29_42af_044c),
            ("vector_collection_mgmt.rs", 0x43e3_4190_699d_21d2),
            ("vector_distributed.rs", 0x79fe_7bef_f198_b8a8),
            ("vector_durability.rs", 0x157d_557c_eca2_b936),
            ("vector_extension_isolation.rs", 0x26e8_7f77_fcdc_dbc7),
            ("vector_filter.rs", 0x016a_4dbe_85a9_967f),
            ("vector_lifecycle.rs", 0xfe5b_22d2_e846_5e03),
            ("vector_matrix_audit.rs", 0x187e_034e_341e_97e6),
            ("vector_nearest.rs", 0x1cd4_745e_d609_6fbe),
            ("vector_observability.rs", 0x244b_330a_4563_053d),
            ("vector_out_of_scope.rs", 0x6fe4_53c1_8660_5bfc),
            ("vector_protocols.rs", 0xf400_2cf2_3ef5_856a),
            ("vector_query_api.rs", 0xc21b_f150_bfee_bc7e),
        ],
    },
    Suite {
        id: "021-time-series",
        glob_prefix: "ts_",
        files: &[
            ("ts_admin_lifecycle.rs", 0xa399_77df_25f8_d30d),
            ("ts_append_range.rs", 0xea97_a494_993c_16f3),
            ("ts_distributed.rs", 0x7936_5385_3247_64f8),
            ("ts_durability.rs", 0xd642_9c39_1ac3_fb00),
            // 025 wired the two columnar descriptors (`columnar_table` L3,
            // `mergetree` L0) into the complete-product baseline (+9).
            ("ts_extension_isolation.rs", 0xa308_029a_865a_c648),
            ("ts_histograms_exemplars.rs", 0x745d_d196_98f1_561e),
            ("ts_matrix_audit.rs", 0xcf63_9b6f_05e2_e9ba),
            ("ts_observability.rs", 0x279c_6bd0_8825_be94),
            ("ts_out_of_scope.rs", 0x3584_b236_2017_8a1e),
            ("ts_prometheus.rs", 0xad6c_a071_d9bb_65dd),
            ("ts_protocols.rs", 0xa5f9_7981_93c0_350f),
            ("ts_rollups_dedup_ooo.rs", 0x6f00_6f64_0458_b168),
            ("ts_routing_staleness_bounds.rs", 0x16f0_2721_2e29_e983),
        ],
    },
    Suite {
        id: "handler-prometheus",
        glob_prefix: "",
        files: &[("ts_prometheus.rs", 0xad6c_a071_d9bb_65dd)],
    },
];

fn tests_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests")
}

fn artifact() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .join("specs/023-opensearch/artifacts/regression-fence.md")
}

/// FNV-1a 64 over the file bytes. No dependency, and stable across platforms.
fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Every `*.rs` in `tests/` belonging to the suite: the glob matches plus the
/// explicitly pinned files. The command must run every pinned file, so the two
/// S3 files outside the `dialect_s3_` prefix are included.
fn suite_files(suite: &Suite) -> Vec<String> {
    let mut found: BTreeSet<String> = suite
        .files
        .iter()
        .map(|(name, _)| (*name).to_string())
        .collect();
    if !suite.glob_prefix.is_empty() {
        let dir = tests_dir();
        for name in std::fs::read_dir(&dir)
            .unwrap_or_else(|error| panic!("cannot read {}: {error}", dir.display()))
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.starts_with(suite.glob_prefix) && name.ends_with(".rs"))
        {
            found.insert(name);
        }
    }
    found.into_iter().collect()
}

fn command_for(suite: &Suite) -> String {
    let mut command =
        String::from("cargo test -p spacestorage-conformance --features complete-product");
    for file in suite_files(suite) {
        let stem = file.trim_end_matches(".rs");
        command.push_str(&format!(" --test {stem}"));
    }
    command
}

#[test]
fn os_regression_fence_suites_are_unchanged() {
    let dir = tests_dir();
    let mut defects = Vec::new();
    for suite in SUITES {
        let actual = suite_files(suite);
        let expected: BTreeSet<&str> = suite.files.iter().map(|(name, _)| *name).collect();
        for name in &actual {
            if !expected.contains(name.as_str()) {
                defects.push(format!(
                    "{}: `{name}` is a new suite file with no pinned fingerprint",
                    suite.id
                ));
            }
        }
        for (name, pinned) in suite.files {
            let path = dir.join(name);
            let Ok(bytes) = std::fs::read(&path) else {
                defects.push(format!("{}: `{name}` is missing", suite.id));
                continue;
            };
            let actual = fnv1a64(&bytes);
            if actual != *pinned {
                defects.push(format!(
                    "{}: `{name}` changed (pinned 0x{pinned:016x}, now 0x{actual:016x})",
                    suite.id
                ));
            }
        }
        assert!(
            !suite.files.is_empty(),
            "{}: the fence has no files, so it proves nothing",
            suite.id
        );
    }
    assert!(
        defects.is_empty(),
        "the regression fence moved — every change below is a deliberate 017/019/020/021/\
         first-binary change and needs the same review:\n{}",
        defects.join("\n")
    );
}

#[test]
fn os_regression_fence_commands_are_documented() {
    let path = artifact();
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
    let mut defects = Vec::new();
    for suite in SUITES {
        let command = command_for(suite);
        if !text.contains(&command) {
            defects.push(format!(
                "{}: regression-fence.md does not document this runnable command:\n  {command}",
                suite.id
            ));
        }
        if !text.contains(suite.id) {
            defects.push(format!("{}: the artifact never names the suite", suite.id));
        }
    }
    assert!(
        defects.is_empty(),
        "the documented regression commands drifted from the fence:\n{}",
        defects.join("\n")
    );
}

#[test]
fn the_fence_covers_every_declared_regression_suite() {
    let ids: Vec<&str> = SUITES.iter().map(|suite| suite.id).collect();
    assert_eq!(
        ids,
        vec![
            "first-binary",
            "017-redis",
            "019-s3",
            "020-vector",
            "021-time-series",
            "handler-prometheus",
        ],
        "SC-014 names exactly these suites"
    );
    // The S3 suite includes the two non-`dialect_s3_` files, so the glob alone
    // is not the suite.
    let s3 = SUITES
        .iter()
        .find(|suite| suite.id == "019-s3")
        .expect("s3");
    assert!(
        s3.files
            .iter()
            .any(|(name, _)| *name == "s3_matrix_audit.rs")
    );
    // The Prometheus handler is a slice of `021` and is fenced on its own.
    let prometheus = SUITES
        .iter()
        .find(|suite| suite.id == "handler-prometheus")
        .expect("prometheus");
    assert_eq!(prometheus.files.len(), 1);
}
