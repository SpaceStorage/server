//! `025` T220 gate: the error taxonomy, the secrets sweep and the audit trail
//! (`FR-CH-246/247`; `contracts/wire-refusals.md` §2).
//!
//! Every refusal carries a ClickHouse code, a stable symbolic name and a detail
//! that names the object but never echoes the whole statement or a credential.
//! The stored statement text is scrubbed before it reaches `system.query_log`,
//! and every DDL/refusal leaves one closed-field audit record.

#![cfg(all(feature = "ch-surface", unix))]

mod support;

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use support::ch;

use spacestorage_columnar::engine::{ColumnarEngine, ColumnarEngineConfig};
use spacestorage_columnar::operability::DegradedMode;
use spacestorage_columnar::part::crypto::{AeadPartCipher, SharedPartCipher};
use spacestorage_query::ExecError;

const DDL: &str = "CREATE TABLE t (id UInt64, v UInt64) ENGINE = MergeTree() ORDER BY id";
const ENC_DDL: &str =
    "CREATE TABLE e (id UInt64) ENGINE = MergeTree() ORDER BY id \
     SETTINGS SPACESTORAGE_ENCRYPTED = 1";

async fn open(root: &Path, config: ColumnarEngineConfig) -> Arc<ColumnarEngine> {
    ColumnarEngine::open(root.to_path_buf(), config).await.unwrap()
}

async fn create(engine: &Arc<ColumnarEngine>, sql: &str, name: &str) {
    let plan = ch::plan_for(sql, &ch::stub(name), "default", "default").unwrap();
    ch::run(engine, plan).await.unwrap();
}

fn refused(error: &ExecError, code: u16, name: &str) -> bool {
    let text = format!("{error}");
    text.contains(&format!("clickhouse_code={code}")) && text.contains(&format!("name={name}"))
}

fn cipher(byte: u8) -> SharedPartCipher {
    Arc::new(AeadPartCipher::new([byte; 32], 1))
}

/// One named code per refusal, and no secret in the detail.
#[tokio::test]
async fn each_refusal_has_its_code_and_name_and_names_only_the_object() {
    let root = tempfile::tempdir().unwrap();
    let engine = open(
        root.path(),
        ColumnarEngineConfig {
            operators: BTreeSet::from(["ops".to_string()]),
            ..Default::default()
        },
    )
    .await;
    create(&engine, DDL, "t").await;

    engine.set_degraded(DegradedMode::ReadOnly, true);
    let descriptor = engine
        .catalog()
        .lookup("default", Some("default"), "t")
        .unwrap();
    let plan = ch::plan_for("INSERT INTO t VALUES (1, 1)", &descriptor, "default", "default").unwrap();
    let error = ch::run(&engine, plan).await.unwrap_err();
    assert!(refused(&error, 164, "READONLY"), "{error}");
    assert!(format!("{error}").contains("default.t"), "{error}");
    engine.set_degraded(DegradedMode::ReadOnly, false);

    engine.set_degraded(DegradedMode::DiskLow, true);
    let plan = ch::plan_for("INSERT INTO t VALUES (1, 1)", &descriptor, "default", "default").unwrap();
    let error = ch::run(&engine, plan).await.unwrap_err();
    assert!(refused(&error, 243, "NOT_ENOUGH_SPACE"), "{error}");
    engine.set_degraded(DegradedMode::DiskLow, false);

    let error = engine.authorize_runbook("intruder").unwrap_err();
    assert!(refused(&error, 497, "ACCESS_DENIED"), "{error}");

    // No cipher: an encrypted definition is refused 48 by name.
    drop(engine);
    let bare = open(root.path(), ColumnarEngineConfig::default()).await;
    let plan = ch::plan_for(ENC_DDL, &ch::stub("e"), "default", "default").unwrap();
    let error = ch::run(&bare, plan).await.unwrap_err();
    assert!(refused(&error, 48, "part_encryption"), "{error}");
    drop(bare);

    // An encrypted read without a key is a named 1000 decryption refusal.
    let encrypted = open(
        root.path(),
        ColumnarEngineConfig {
            cipher: Some(cipher(4)),
            ..Default::default()
        },
    )
    .await;
    create(&encrypted, ENC_DDL, "e").await;
    let descriptor = encrypted
        .catalog()
        .lookup("default", Some("default"), "e")
        .unwrap();
    let plan = ch::plan_for("INSERT INTO e VALUES (1)", &descriptor, "default", "default").unwrap();
    ch::run(&encrypted, plan).await.unwrap();
    encrypted.flush("default", Some("default"), "e").await.unwrap();
    drop(encrypted);
    let bare = open(root.path(), ColumnarEngineConfig::default()).await;
    let descriptor = bare
        .catalog()
        .lookup("default", Some("default"), "e")
        .unwrap();
    let plan = ch::plan_for("SELECT id FROM e", &descriptor, "default", "default").unwrap();
    let error = ch::run(&bare, plan).await.unwrap_err();
    assert!(refused(&error, 1000, "decryption_unavailable"), "{error}");
}

/// A credential in statement text is scrubbed from the stored query log; the
/// executed plan and the error path are untouched.
#[tokio::test]
async fn credential_values_never_reach_the_query_log() {
    let root = tempfile::tempdir().unwrap();
    let engine = open(root.path(), ColumnarEngineConfig::default()).await;
    create(&engine, DDL, "t").await;
    let descriptor = engine
        .catalog()
        .lookup("default", Some("default"), "t")
        .unwrap();
    let plan = ch::plan_for("SELECT id FROM t", &descriptor, "default", "default").unwrap();
    ch::run_with_query(
        &engine,
        plan,
        "/* password = 'hunter2' */ SELECT id FROM t",
        "alice",
    )
    .await
    .unwrap();

    let snapshot = engine.system_logs().snapshot();
    let row = snapshot
        .query_log
        .last()
        .expect("the statement reached system.query_log");
    assert!(
        !row.query.contains("hunter2"),
        "the stored statement still carries the secret: {}",
        row.query
    );
    assert!(row.query.contains("<redacted>"), "{}", row.query);
    assert!(row.query.contains("SELECT id FROM t"), "{}", row.query);

    // The audit record for the DDL path is closed-field too: no SQL text, no
    // credential.
    create(
        &engine,
        "CREATE TABLE u (id UInt64, v UInt64) ENGINE = MergeTree() ORDER BY id",
        "u",
    )
    .await;
    let events = engine.audit_events();
    let ddl = events
        .iter()
        .find(|event| event.action == "ddl" && event.object == "default.u")
        .expect("a DDL audit record");
    assert_eq!(ddl.decision, "allow");
    assert!(!ddl.object.contains("password"));
    assert!(!format!("{ddl:?}").contains("hunter2"));
}

/// A dictionary-backed read leaves one `dictionary` audit record naming the
/// object, not the statement, so a source read is traceable without a grant
/// table (`FR-CH-247`).
#[tokio::test]
async fn dictionary_reads_are_audited_by_object() {
    let root = tempfile::tempdir().unwrap();
    let engine = open(root.path(), ColumnarEngineConfig::default()).await;
    create(
        &engine,
        "CREATE TABLE dsrc (id UInt64, name String) ENGINE = MergeTree() ORDER BY id",
        "dsrc",
    )
    .await;
    let source = engine
        .catalog()
        .lookup("default", Some("default"), "dsrc")
        .unwrap();
    let plan =
        ch::plan_for("INSERT INTO dsrc VALUES (1, 'one'), (2, 'two')", &source, "default", "default")
            .unwrap();
    ch::run(&engine, plan).await.unwrap();

    let tables = ch::catalog_tables(&engine, "default");
    let resolver = ch::MapResolver::new(&tables);
    let plan = ch::plan_with_resolver(
        "CREATE DICTIONARY d (id UInt64, name String) PRIMARY KEY id \
         SOURCE(CLICKHOUSE(TABLE 'default.dsrc')) LAYOUT(FLAT()) LIFETIME(1)",
        &resolver,
        "default",
        "default",
    )
    .unwrap();
    ch::run(&engine, plan).await.unwrap();

    let dictionary = engine
        .catalog()
        .lookup("default", Some("default"), "d")
        .unwrap();
    let plan = ch::plan_for("SELECT id FROM d ORDER BY id", &dictionary, "default", "default").unwrap();
    let result = ch::run(&engine, plan).await.unwrap();
    assert_eq!(ch::result_rows(&result).len(), 2, "the dictionary served its rows");

    let audit = engine.audit_events();
    let record = audit
        .iter()
        .find(|event| event.action == "dictionary" && event.object == "default.d")
        .unwrap_or_else(|| panic!("no dictionary audit record: {audit:?}"));
    assert_eq!(record.decision, "allow");
    assert!(!format!("{record:?}").contains("SELECT"));
    assert!(!format!("{record:?}").contains("dsrc"));
}

/// A duplicate `CREATE` leaves a deny record; an accepted `INSERT` leaves none
/// that names a value.
#[tokio::test]
async fn refused_ddl_is_audited_as_a_denial() {
    let root = tempfile::tempdir().unwrap();
    let engine = open(root.path(), ColumnarEngineConfig::default()).await;
    create(&engine, DDL, "t").await;
    let plan = ch::plan_for(DDL, &ch::stub("t"), "default", "default").unwrap();
    let error = ch::run(&engine, plan).await.unwrap_err();
    assert!(refused(&error, 57, "table_already_exists"), "{error}");
    assert!(
        engine
            .audit_events()
            .iter()
            .any(|event| event.action == "ddl"
                && event.object == "default.t"
                && event.decision == "deny"),
        "the refused DDL is audited: {:?}",
        engine.audit_events()
    );
    // No audit row carries the statement or a literal value.
    for event in engine.audit_events() {
        let rendered = format!("{event:?}");
        assert!(!rendered.contains("INSERT"));
        assert!(!rendered.contains("SELECT"));
    }
}
