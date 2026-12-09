//! `025` T174: per-column compression codecs.
//!
//! The suite drives the real front end into the in-process `ColumnarEngine`,
//! then reads the durable part file back: the footer must name the exact
//! declared chain, the block bytes must actually be smaller for a repetitive
//! column, and the decoded rows must stay byte-identical. `ALTER TABLE …
//! MODIFY COLUMN … CODEC(…)` is exercised as a durable rewrite, including a
//! codec-only change.
//!
//! Run: `cargo test -p spacestorage-conformance --features ch-types \
//!       --test ch_types_codecs`

mod support;

use std::path::{Path, PathBuf};

use support::ch;

use spacestorage_columnar::manifest::ManifestFile;
use spacestorage_columnar::part::footer::{decode_footer, PartFooter, PartHeader};
use spacestorage_query::columnar_ir::ColumnarTableInfo;
use spacestorage_query::relational::RelationalPlan;
use spacestorage_types::ValueDomain;

type Engine = spacestorage_columnar::engine::ColumnarEngine;

fn plan(
    sql: &str,
    descriptor: &ColumnarTableInfo,
) -> RelationalPlan {
    ch::plan_for(sql, descriptor, "default", "default").unwrap()
}

async fn create(engine: &Engine, name: &str, sql: &str) -> ColumnarTableInfo {
    ch::run(engine, plan(sql, &ch::stub(name))).await.unwrap();
    engine
        .catalog()
        .lookup("default", Some("default"), name)
        .unwrap()
}

async fn rows_of(
    engine: &Engine,
    descriptor: &ColumnarTableInfo,
) -> Vec<Vec<spacestorage_query::relational::LiteralValue>> {
    let sql = format!("SELECT id, s FROM {} ORDER BY id", descriptor.name);
    ch::result_rows(&ch::run(engine, plan(&sql, descriptor)).await.unwrap())
}

fn table_dir(root: &Path, table_id: uuid::Uuid) -> PathBuf {
    root.join("tables").join(table_id.to_string())
}

fn part_paths(root: &Path, descriptor: &ColumnarTableInfo) -> Vec<PathBuf> {
    let dir = table_dir(root, descriptor.table_id);
    let manifest = ManifestFile::load(&dir).unwrap().expect("a manifest");
    manifest
        .parts
        .iter()
        .map(|part| dir.join(&part.part_name))
        .collect()
}

fn footer_of(path: &Path) -> PartFooter {
    let bytes = std::fs::read(path).unwrap();
    let header = PartHeader::decode(&bytes).unwrap();
    decode_footer(&bytes, &header, &path.display().to_string()).unwrap()
}

fn footer_codecs(footer: &PartFooter) -> Vec<Option<String>> {
    (0..footer.column_count)
        .map(|ordinal| footer.column_codec(ordinal).map(str::to_string))
        .collect()
}

fn total_part_bytes(root: &Path, descriptor: &ColumnarTableInfo) -> u64 {
    part_paths(root, descriptor)
        .iter()
        .map(|path| std::fs::metadata(path).unwrap().len())
        .sum()
}

fn repeated_rows(count: usize) -> String {
    let value = "the quick brown fox jumps over the lazy dog 0123456789 abcdefghij";
    let rows: Vec<String> = (0..count).map(|id| format!("({id},'{value}')")).collect();
    rows.join(",")
}

// -- DDL, metadata, DESCRIBE / SHOW CREATE ----------------------------------

#[tokio::test]
async fn declared_chain_is_exact_in_metadata_and_ddl_text() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "t",
        "CREATE TABLE t (id UInt64 CODEC(Delta, ZSTD(3)), s String CODEC(LZ4), plain UInt64) \
         ENGINE = MergeTree() ORDER BY id",
    )
    .await;

    assert_eq!(descriptor.columns[0].codec.as_deref(), Some("Delta, ZSTD(3)"));
    assert_eq!(descriptor.columns[1].codec.as_deref(), Some("LZ4"));
    assert_eq!(descriptor.columns[2].codec, None);

    let describe = ch::result_rows(
        &ch::run(&engine, plan("DESCRIBE TABLE t", &descriptor))
            .await
            .unwrap(),
    );
    let codec_expression: Vec<&str> = describe
        .iter()
        .map(|row| match &row[5] {
            spacestorage_query::relational::LiteralValue::String(value) => value.as_str(),
            other => panic!("codec_expression is not a string: {other:?}"),
        })
        .collect();
    assert_eq!(
        codec_expression,
        vec!["CODEC(Delta, ZSTD(3))", "CODEC(LZ4)", ""]
    );

    let columns = ch::result_rows(
        &ch::run(
            &engine,
            ch::plan_for(
                "SELECT name, compression_codec FROM system.columns \
                 WHERE table = 't' ORDER BY position",
                &spacestorage_columnar::system::descriptor(
                    spacestorage_query::columnar_ir::SystemTable::Columns,
                ),
                "default",
                "system",
            )
            .unwrap(),
        )
        .await
        .unwrap(),
    );
    let rendered: Vec<(String, String)> = columns
        .iter()
        .map(|row| match (&row[0], &row[1]) {
            (
                spacestorage_query::relational::LiteralValue::String(name),
                spacestorage_query::relational::LiteralValue::String(codec),
            ) => (name.clone(), codec.clone()),
            other => panic!("system.columns row is not two strings: {other:?}"),
        })
        .collect();
    assert_eq!(
        rendered,
        vec![
            ("id".into(), "CODEC(Delta, ZSTD(3))".into()),
            ("s".into(), "CODEC(LZ4)".into()),
            ("plain".into(), "CODEC(NONE)".into()),
        ]
    );

    let show = ch::result_rows(
        &ch::run(&engine, plan("SHOW CREATE TABLE t", &descriptor))
            .await
            .unwrap(),
    );
    let statement = match &show[0][0] {
        spacestorage_query::relational::LiteralValue::String(text) => text.clone(),
        other => panic!("SHOW CREATE is not a string: {other:?}"),
    };
    assert!(statement.contains("CODEC(Delta, ZSTD(3))"), "{statement}");
    assert!(statement.contains("CODEC(LZ4)"), "{statement}");
    assert!(!statement.contains("plain UInt64 CODEC"), "{statement}");
}

// -- real compression and byte-identical reads ------------------------------

#[tokio::test]
async fn zstd_and_lz4_parts_are_smaller_and_decode_identically() {
    let (engine, dir) = ch::open_engine().await;
    let zstd = create(
        &engine,
        "z",
        "CREATE TABLE z (id UInt64, s String CODEC(ZSTD(3))) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    let lz4 = create(
        &engine,
        "l",
        "CREATE TABLE l (id UInt64, s String CODEC(LZ4)) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    let raw = create(
        &engine,
        "r",
        "CREATE TABLE r (id UInt64, s String) ENGINE = MergeTree() ORDER BY id",
    )
    .await;

    let payload = repeated_rows(2_000);
    for descriptor in [&zstd, &lz4, &raw] {
        assert_eq!(
            ch::run(
                &engine,
                plan(
                    &format!("INSERT INTO {} VALUES {}", descriptor.name, payload),
                    descriptor,
                ),
            )
            .await
            .unwrap()
            .rows,
            2_000
        );
    }

    let raw_bytes = total_part_bytes(dir.path(), &raw);
    let zstd_bytes = total_part_bytes(dir.path(), &zstd);
    let lz4_bytes = total_part_bytes(dir.path(), &lz4);
    assert!(
        zstd_bytes < raw_bytes,
        "ZSTD part {zstd_bytes} is not smaller than raw {raw_bytes}"
    );
    assert!(
        lz4_bytes < raw_bytes,
        "LZ4 part {lz4_bytes} is not smaller than raw {raw_bytes}"
    );

    // The decoded rows are identical to the uncompressed table.
    let expected = rows_of(&engine, &raw).await;
    assert_eq!(rows_of(&engine, &zstd).await, expected);
    assert_eq!(rows_of(&engine, &lz4).await, expected);

    // The footer records the exact chain per ordinal; the plain table records
    // none and therefore reads back as `NONE`.
    let zstd_footer = footer_of(&part_paths(dir.path(), &zstd)[0]);
    assert_eq!(
        footer_codecs(&zstd_footer),
        vec![None, Some("ZSTD(3)".into())]
    );
    let lz4_footer = footer_of(&part_paths(dir.path(), &lz4)[0]);
    assert_eq!(
        footer_codecs(&lz4_footer),
        vec![None, Some("LZ4".into())]
    );
    let raw_footer = footer_of(&part_paths(dir.path(), &raw)[0]);
    assert_eq!(footer_codecs(&raw_footer), vec![None, None]);
}

/// A part written without any declared codec has no metadata and is read as
/// `NONE`; this is the backward-compatible path old parts take.
#[tokio::test]
async fn part_without_codec_metadata_reads_as_none() {
    let (engine, dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "t",
        "CREATE TABLE t (id UInt64, s String) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    ch::run(
        &engine,
        plan("INSERT INTO t VALUES (1, 'a'), (2, 'b')", &descriptor),
    )
    .await
    .unwrap();

    let footer = footer_of(&part_paths(dir.path(), &descriptor)[0]);
    assert_eq!(footer_codecs(&footer), vec![None, None]);
    assert_eq!(footer.column_codec(0), None);
    assert_eq!(footer.column_codec(1), None);

    let rows = ch::result_rows(
        &ch::run(&engine, plan("SELECT id, s FROM t ORDER BY id", &descriptor))
            .await
            .unwrap(),
    );
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1][1], spacestorage_query::relational::LiteralValue::String("b".into()));
}

// -- transform codecs -------------------------------------------------------

/// Every transform is reversible on real data and the footer records the exact
/// chain, including a transform composed with a compression codec.
#[tokio::test]
async fn transform_codecs_round_trip_exactly() {
    use spacestorage_query::relational::LiteralValue;

    let (engine, dir) = ch::open_engine().await;

    let cases: Vec<(&str, &str, &str, &str, Vec<LiteralValue>, &str)> = vec![
        (
            "delta",
            "CREATE TABLE delta (v UInt64 CODEC(Delta)) ENGINE = MergeTree() ORDER BY v",
            "INSERT INTO delta VALUES (1), (2), (5), (100), (101)",
            "SELECT v FROM delta ORDER BY v",
            vec![
                LiteralValue::UInt(1),
                LiteralValue::UInt(2),
                LiteralValue::UInt(5),
                LiteralValue::UInt(100),
                LiteralValue::UInt(101),
            ],
            "Delta",
        ),
        (
            "dd",
            "CREATE TABLE dd (v UInt64 CODEC(DoubleDelta)) ENGINE = MergeTree() ORDER BY v",
            "INSERT INTO dd VALUES (10), (11), (13), (16), (20)",
            "SELECT v FROM dd ORDER BY v",
            vec![
                LiteralValue::UInt(10),
                LiteralValue::UInt(11),
                LiteralValue::UInt(13),
                LiteralValue::UInt(16),
                LiteralValue::UInt(20),
            ],
            "DoubleDelta",
        ),
        (
            "gor",
            "CREATE TABLE gor (v Float64 CODEC(Gorilla), id UInt64) ENGINE = MergeTree() ORDER BY id",
            "INSERT INTO gor VALUES (1.5, 1), (1.5, 2), (-2.25, 3), (1e300, 4)",
            "SELECT v FROM gor ORDER BY id",
            vec![
                LiteralValue::Float(1.5),
                LiteralValue::Float(1.5),
                LiteralValue::Float(-2.25),
                LiteralValue::Float(1e300),
            ],
            "Gorilla",
        ),
        (
            "t64",
            "CREATE TABLE t64 (v UInt64 CODEC(T64)) ENGINE = MergeTree() ORDER BY v",
            "INSERT INTO t64 VALUES (0), (255), (256), (65535), (70000)",
            "SELECT v FROM t64 ORDER BY v",
            vec![
                LiteralValue::UInt(0),
                LiteralValue::UInt(255),
                LiteralValue::UInt(256),
                LiteralValue::UInt(65_535),
                LiteralValue::UInt(70_000),
            ],
            "T64",
        ),
        (
            "combo",
            "CREATE TABLE combo (v UInt64 CODEC(Delta, ZSTD(1))) ENGINE = MergeTree() ORDER BY v",
            "INSERT INTO combo VALUES (5), (6), (7), (8)",
            "SELECT v FROM combo ORDER BY v",
            vec![
                LiteralValue::UInt(5),
                LiteralValue::UInt(6),
                LiteralValue::UInt(7),
                LiteralValue::UInt(8),
            ],
            "Delta, ZSTD(1)",
        ),
        (
            "snappy",
            "CREATE TABLE snappy (v String CODEC(Snappy)) ENGINE = MergeTree() ORDER BY v",
            "INSERT INTO snappy VALUES ('a'), ('a'), ('b'), ('cccccccccccc')",
            "SELECT v FROM snappy ORDER BY v",
            vec![
                LiteralValue::String("a".into()),
                LiteralValue::String("a".into()),
                LiteralValue::String("b".into()),
                LiteralValue::String("cccccccccccc".into()),
            ],
            "Snappy",
        ),
    ];

    for (name, create_sql, insert_sql, select_sql, expected, chain) in cases {
        let descriptor = create(&engine, name, create_sql).await;
        ch::run(&engine, plan(insert_sql, &descriptor)).await.unwrap();

        let rows = ch::result_rows(&ch::run(&engine, plan(select_sql, &descriptor)).await.unwrap());
        let actual: Vec<LiteralValue> = rows.into_iter().map(|row| row[0].clone()).collect();
        assert_eq!(actual, expected, "codec {chain} changed the decoded values");

        let footer = footer_of(&part_paths(dir.path(), &descriptor)[0]);
        assert_eq!(
            footer_codecs(&footer).first().and_then(|codec| codec.as_deref()),
            Some(chain),
            "codec {chain} footer"
        );
    }
}

// -- durable rewrite --------------------------------------------------------

#[tokio::test]
async fn modify_column_codec_rewrites_parts_durably() {
    let (engine, dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "t",
        "CREATE TABLE t (id UInt64, s String CODEC(LZ4)) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    let rows: Vec<String> = (0..50).map(|id| format!("({id},'value-{id}')")).collect();
    ch::run(
        &engine,
        plan(&format!("INSERT INTO t VALUES {}", rows.join(",")), &descriptor),
    )
    .await
    .unwrap();
    let before = ch::result_rows(
        &ch::run(&engine, plan("SELECT id, s FROM t ORDER BY id", &descriptor))
            .await
            .unwrap(),
    );

    // Codec-only change: the type stays `String`, the chain becomes ZSTD.
    ch::run(
        &engine,
        plan("ALTER TABLE t MODIFY COLUMN s String CODEC(ZSTD(1))", &descriptor),
    )
    .await
    .unwrap();
    let updated = engine
        .catalog()
        .lookup("default", Some("default"), "t")
        .unwrap();
    assert_eq!(updated.columns[1].codec.as_deref(), Some("ZSTD(1)"));
    assert_eq!(
        updated.columns[1].domain,
        ValueDomain::Utf8,
        "codec-only change keeps the type"
    );
    let after = ch::result_rows(
        &ch::run(&engine, plan("SELECT id, s FROM t ORDER BY id", &updated))
            .await
            .unwrap(),
    );
    assert_eq!(after, before, "the rewrite preserves every row");
    for path in part_paths(dir.path(), &updated) {
        assert_eq!(
            footer_codecs(&footer_of(&path)),
            vec![None, Some("ZSTD(1)".into())],
            "{}",
            path.display()
        );
    }

    // A second codec-only change (ZSTD → LZ4) also works.
    ch::run(
        &engine,
        plan("ALTER TABLE t MODIFY COLUMN s String CODEC(LZ4)", &updated),
    )
    .await
    .unwrap();
    let updated = engine
        .catalog()
        .lookup("default", Some("default"), "t")
        .unwrap();
    assert_eq!(updated.columns[1].codec.as_deref(), Some("LZ4"));
    for path in part_paths(dir.path(), &updated) {
        assert_eq!(
            footer_codecs(&footer_of(&path)),
            vec![None, Some("LZ4".into())],
            "{}",
            path.display()
        );
    }

    // A `MODIFY COLUMN` without `CODEC(...)` keeps the existing chain.
    ch::run(
        &engine,
        plan("ALTER TABLE t MODIFY COLUMN s String", &updated),
    )
    .await
    .unwrap();
    let updated = engine
        .catalog()
        .lookup("default", Some("default"), "t")
        .unwrap();
    assert_eq!(updated.columns[1].codec.as_deref(), Some("LZ4"));
    let final_rows = ch::result_rows(
        &ch::run(&engine, plan("SELECT id, s FROM t ORDER BY id", &updated))
            .await
            .unwrap(),
    );
    assert_eq!(final_rows, before);
}

// -- named refusals ---------------------------------------------------------

#[tokio::test]
async fn unknown_and_bad_codecs_are_refused_by_name() {
    let unknown = ch::plan_for(
        "CREATE TABLE t (id UInt64 CODEC(BOGUS)) ENGINE = MergeTree() ORDER BY id",
        &ch::stub("t"),
        "default",
        "default",
    )
    .unwrap_err();
    assert_eq!(unknown.code, 48, "{unknown}");
    assert!(
        unknown.message.to_ascii_lowercase().contains("bogus"),
        "{}",
        unknown.message
    );

    let lz4hc = ch::plan_for(
        "CREATE TABLE t (id UInt64 CODEC(LZ4HC)) ENGINE = MergeTree() ORDER BY id",
        &ch::stub("t"),
        "default",
        "default",
    )
    .unwrap_err();
    assert_eq!(lz4hc.code, 48, "{lz4hc}");
    assert!(lz4hc.message.contains("LZ4HC"), "{}", lz4hc.message);

    let level = ch::plan_for(
        "CREATE TABLE t (id UInt64 CODEC(ZSTD(99))) ENGINE = MergeTree() ORDER BY id",
        &ch::stub("t"),
        "default",
        "default",
    )
    .unwrap_err();
    assert_eq!(level.code, 36, "{level}");
    assert!(level.message.contains("99"), "{}", level.message);

    let wrong_domain = ch::plan_for(
        "CREATE TABLE t (s String CODEC(Delta)) ENGINE = MergeTree() ORDER BY s",
        &ch::stub("t"),
        "default",
        "default",
    )
    .unwrap_err();
    assert_eq!(wrong_domain.code, 36, "{wrong_domain}");
    assert!(
        wrong_domain.message.contains("Delta"),
        "{}",
        wrong_domain.message
    );
}
