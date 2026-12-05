//! `025` W0: the feature graph is additive and the front end stays optional.
//!
//! The assertions read the checked-in manifests (the shipped build graph), not a
//! copy of it, so a manifest edit that breaks isolation fails here too.

use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(relative: &str) -> String {
    let path = workspace_root().join(relative);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()))
}

/// Collapse whitespace so a TOML array can be matched with one stable spelling.
fn compact(text: &str) -> String {
    text.chars().filter(|ch| !ch.is_whitespace()).collect()
}

fn crate_section<'a>(manifest: &'a str, header: &str) -> &'a str {
    let start = manifest
        .find(header)
        .unwrap_or_else(|| panic!("{header} missing"));
    let rest = &manifest[start + header.len()..];
    let end = rest.find("\n[").unwrap_or(rest.len());
    &rest[..end]
}

/// T033: the documented implication chain exists and nothing new is required by
/// a default build.
#[test]
fn wave0_feature_graph_is_additive() {
    let root = compact(&read("Cargo.toml"));
    for member in ["crates/chsql", "crates/columnar"] {
        assert!(
            root.contains(&format!("\"{member}\"")),
            "{member} is not a workspace member"
        );
    }

    let release = compact(&read("crates/release-profile/Cargo.toml"));
    let config = compact(&read("crates/config/Cargo.toml"));
    let chain = [
        ("ch-core", "ch-core"),
        ("ch-analytics", "ch-analytics"),
        ("ch-types", "ch-types"),
        ("ch-cluster", "ch-cluster"),
        ("ch-surface", "ch-surface"),
        ("ch-ui", "ch-ui"),
        ("ch-complete", "ch-complete"),
    ];
    for (index, (release_feature, config_feature)) in chain.iter().enumerate() {
        assert!(
            release.contains(&format!("{release_feature}=[")),
            "release-profile has no {release_feature}"
        );
        assert!(
            release.contains(&format!("\"spacestorage-config/{config_feature}\"")),
            "release-profile {release_feature} does not forward to config"
        );
        assert!(
            config.contains(&format!("{config_feature}=[")),
            "config has no {config_feature}"
        );
        if index > 0 {
            let previous = chain[index - 1].0;
            assert!(
                release.contains(&format!("{release_feature}=[\"{previous}\"")),
                "release-profile {release_feature} does not include {previous}"
            );
            assert!(
                config.contains(&format!("{config_feature}=[\"{previous}\"")),
                "config {config_feature} does not include {previous}"
            );
        }
    }

    let handler = compact(&read("crates/handler-clickhouse/Cargo.toml"));
    assert!(
        handler.contains("clickhouse=[\"dep:spacestorage-chsql\",\"dep:spacestorage-columnar\"]"),
        "handler clickhouse feature is missing or not the documented pair"
    );
    assert!(
        handler.contains("ch-failpoints=[\"spacestorage-columnar/ch-failpoints\"]"),
        "handler ch-failpoints does not forward to columnar"
    );
    for dependency in ["spacestorage-chsql", "spacestorage-columnar"] {
        let declaration = format!("{dependency}={{path=\"../");
        let start = handler
            .find(&declaration)
            .unwrap_or_else(|| panic!("handler does not declare {dependency}"));
        let end = handler[start..].find('}').map(|offset| start + offset).unwrap();
        assert!(
            handler[start..end].contains("optional=true"),
            "handler {dependency} is not optional"
        );
    }

    let node = compact(&read("crates/node/Cargo.toml"));
    assert!(
        node.contains(
            "clickhouse=[\"spacestorage-handler-clickhouse/clickhouse\",\"dep:spacestorage-columnar\"]"
        ),
        "node does not forward clickhouse to the handler and the columnar engine"
    );
    assert!(
        node.contains("ch-failpoints=[\"spacestorage-handler-clickhouse/ch-failpoints\"]"),
        "node does not forward ch-failpoints"
    );

    let daemon = compact(&read("crates/spacestoraged/Cargo.toml"));
    assert!(
        daemon.contains("clickhouse=[\"spacestorage-node/clickhouse\"]"),
        "spacestoraged does not forward clickhouse to the node"
    );
    assert!(
        daemon.contains("ch-failpoints=[\"spacestorage-node/ch-failpoints\"]"),
        "spacestoraged does not forward ch-failpoints"
    );

    let conformance = read("crates/conformance/Cargo.toml");
    let compact_conformance = compact(&conformance);
    for feature in ["ch-core", "ch-analytics", "ch-types", "ch-cluster", "ch-surface", "ch-ui", "ch-complete"] {
        assert!(
            compact_conformance.contains(&format!("{feature}=[")),
            "conformance has no {feature}"
        );
    }
    assert!(
        compact_conformance
            .contains("ch-core=[\"spacestorage-release-profile/ch-core\",\"spacestorage-handler-clickhouse/clickhouse\",\"spacestorage-node/clickhouse\"]"),
        "conformance ch-core does not forward to release-profile+handler+node"
    );
    assert!(
        compact_conformance.contains("ch-failpoints=[\"spacestorage-node/ch-failpoints\",\"spacestorage-columnar/ch-failpoints\"]"),
        "conformance ch-failpoints does not forward"
    );

    // Non-optional dev-dependencies: the tests need the real crates, and the
    // default node graph still must not link them (the isolation script owns
    // that half).
    let dev = crate_section(&conformance, "[dev-dependencies]");
    for dependency in ["spacestorage-chsql", "spacestorage-columnar"] {
        assert!(
            dev.contains(&format!("{dependency} =")) || dev.contains(&format!("{dependency}=")),
            "conformance dev-dependencies do not include {dependency}"
        );
        assert!(
            !dev.contains(&format!("{dependency} = {{ path = \"../chsql\", optional"))
                && !dev.contains(&format!("{dependency}={{path=\"../chsql\",optional")),
            "conformance dev-dependency {dependency} must not be optional"
        );
    }

    // No wave is on by default; `default ch-*` would link the front end into
    // every test run and defeat the gate.
    assert!(
        !compact_conformance
            .contains("default=[\"migration-backup\",\"ch-"),
        "a ch-* wave must not be a default conformance feature"
    );
    assert!(
        !compact(&read("crates/handler-clickhouse/Cargo.toml")).contains("default=[\"clickhouse\"]"),
        "handler clickhouse must not be on by default"
    );
}

/// T033: with `ch-core` off the `021` classifier decides first, and `chsql` only
/// sees statements it declines. A classification never depends on `contains`.
#[test]
fn wave0_timeseries_classifier_declines_before_the_front_end() {
    use spacestorage_handler_clickhouse::{ChStatement, classify_timeseries};

    // A plain analytics statement is not a `021` statement.
    assert!(matches!(classify_timeseries("SELECT 1"), Ok(None)));
    assert!(matches!(
        classify_timeseries("SELECT * FROM events WHERE id > 1"),
        Ok(None)
    ));
    // A `021` MergeTree statement is claimed by the classifier, with no `chsql`
    // involvement (the front end would refuse `toDate`/`now` etc.).
    assert!(matches!(
        classify_timeseries(
            "CREATE TABLE metrics (series String, ts DateTime, value Float64) ENGINE = MergeTree() ORDER BY (series, ts)"
        ),
        Ok(Some(ChStatement::CreateTable { .. }))
    ));
    // A non-MergeTree engine is still refused by the `021` classifier, which
    // runs first; W1 hands this surface to the front end. W0 must not change the
    // existing precedence, so the classifier refuses by name instead of guessing.
    let refusal = classify_timeseries("CREATE TABLE t (a UInt64) ENGINE = Log() ORDER BY a")
        .expect_err("the 021 classifier still owns non-MergeTree engines");
    assert!(
        format!("{refusal:?}").to_ascii_lowercase().contains("log"),
        "{refusal:?}"
    );
}
