//! Index-layer tests: lifecycle, versions, search, aggregations and the crash
//! boundary (`T053`–`T055`).

use std::sync::{Arc, RwLock};

use serde_json::{json, Value};
use tempfile::TempDir;

use spacestorage_storage::SyncMode;
use spacestorage_types::ContainerCatalog;

use crate::index::{IndexEngine, OpType, RefreshPolicy, VersionType, WriteParams};
use crate::query::parse_search_request;
use crate::SearchOptions;

fn catalog() -> Arc<RwLock<ContainerCatalog>> {
    Arc::new(RwLock::new(ContainerCatalog::complete_product()))
}

async fn engine(dir: &TempDir) -> IndexEngine {
    open(dir, catalog()).await
}

async fn open(dir: &TempDir, catalog: Arc<RwLock<ContainerCatalog>>) -> IndexEngine {
    IndexEngine::open(
        SearchOptions::rooted_at(dir.path()),
        catalog,
        "testns",
        "node-1",
        SyncMode::Fdatasync,
    )
    .await
    .expect("engine opens")
}

fn write_params() -> WriteParams {
    WriteParams {
        refresh: RefreshPolicy::True,
        ..WriteParams::default()
    }
}

fn search(engine: &IndexEngine, index: &str, body: Value) -> Value {
    let request = parse_search_request("", &body).expect("request parses");
    engine
        .search(index, &request)
        .expect("search succeeds")
        .to_json()
}

fn ids(response: &Value) -> Vec<String> {
    response["hits"]["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["_id"].as_str().unwrap().to_string())
        .collect()
}

fn mapping() -> Value {
    json!({
        "properties": {
            "title": {"type": "text"},
            "status": {"type": "keyword"},
            "when": {"type": "date"},
            "price": {"type": "double"},
            "flag": {"type": "boolean"},
            "n": {"type": "long"}
        }
    })
}

#[tokio::test]
async fn an_index_is_created_read_and_deleted() {
    let dir = TempDir::new().unwrap();
    let engine = engine(&dir).await;
    let metadata = engine
        .create_index(
            "orders",
            &json!({
                "settings": {"number_of_shards": 1, "number_of_replicas": 1},
                "mappings": mapping(),
                "aliases": {"orders_live": {}}
            }),
        )
        .await
        .expect("created");
    assert_eq!(metadata.settings.number_of_shards, 1);

    let body = engine.get_index("orders").expect("get");
    assert_eq!(body["settings"]["index"]["number_of_replicas"], 1);
    assert_eq!(body["settings"]["index"]["number_of_shards"], 1);
    assert_eq!(body["mappings"]["properties"]["title"]["type"], "text");
    assert!(body["aliases"]["orders_live"].is_object());
    assert_eq!(engine.health("orders").unwrap()["status"], "yellow");

    let error = engine
        .create_index("orders", &json!({}))
        .await
        .expect_err("duplicate");
    assert!(matches!(error, crate::SearchError::IndexAlreadyExists { .. }));

    let error = engine
        .create_index("too_many", &json!({"settings": {"number_of_shards": 5}}))
        .await
        .expect_err("shards");
    assert_eq!(error.code(), "illegal_argument_exception");
    assert!(
        error.to_string().contains("[number_of_shards] is [5]"),
        "{error}"
    );
    assert!(
        error.to_string().contains("exactly 1 shard per index"),
        "{error}"
    );

    engine.delete_index("orders").expect("deleted");
    assert!(matches!(
        engine.get_index("orders"),
        Err(crate::SearchError::IndexNotFound { .. })
    ));
    assert_eq!(
        engine
            .catalog()
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .list()
            .count(),
        0
    );

    let engine = engine;
    drop(engine);
    let leftover = dir.path().join("ns/testns");
    assert!(
        !leftover.exists()
            || std::fs::read_dir(&leftover)
                .map(|entries| entries.count() == 0)
                .unwrap_or(true)
    );
}

#[tokio::test]
async fn versions_conflicts_and_optimistic_concurrency_are_enforced() {
    let dir = TempDir::new().unwrap();
    let engine = engine(&dir).await;
    engine
        .create_index("orders", &json!({"mappings": mapping()}))
        .await
        .unwrap();
    let source = json!({"title": "first", "status": "new"});

    let created = engine
        .index_document("orders", Some("1"), &source, &write_params())
        .await
        .unwrap();
    assert_eq!(created.result, "created");
    assert_eq!(created.version, 1);
    assert_eq!(created.seq_no, 0);
    assert_eq!(created.primary_term, 1);

    let updated = engine
        .index_document("orders", Some("1"), &source, &write_params())
        .await
        .unwrap();
    assert_eq!(updated.result, "updated");
    assert_eq!(updated.version, 2);
    assert_eq!(updated.seq_no, 1);

    let mut params = write_params();
    params.op_type = OpType::Create;
    let conflict = engine
        .index_document("orders", Some("1"), &source, &params)
        .await
        .unwrap_err();
    assert!(matches!(
        conflict,
        crate::SearchError::VersionConflict {
            expected: 0,
            actual: 2,
            ..
        }
    ));

    let mut params = write_params();
    params.version = Some(5);
    params.version_type = Some(VersionType::External);
    let external = engine
        .index_document("orders", Some("1"), &source, &params)
        .await
        .unwrap();
    assert_eq!(external.version, 5);
    let conflict = engine
        .index_document("orders", Some("1"), &source, &params)
        .await
        .unwrap_err();
    assert_eq!(conflict.code(), "version_conflict_engine_exception");

    let mut params = write_params();
    params.version = Some(5);
    params.version_type = Some(VersionType::ExternalGte);
    let equal = engine
        .index_document("orders", Some("1"), &source, &params)
        .await
        .unwrap();
    assert_eq!(equal.version, 5);

    let mut params = write_params();
    params.if_seq_no = Some(99);
    params.if_primary_term = Some(1);
    let conflict = engine
        .delete_document("orders", "1", &params)
        .await
        .unwrap_err();
    assert_eq!(conflict.code(), "version_conflict_engine_exception");
    assert!(engine.get_document("orders", "1", None).unwrap().found);

    let deleted = engine
        .delete_document("orders", "1", &write_params())
        .await
        .unwrap();
    assert_eq!(deleted.result, "deleted");
    let missing = engine
        .delete_document("orders", "1", &write_params())
        .await
        .unwrap();
    assert_eq!(missing.result, "not_found");
    assert!(!engine.get_document("orders", "1", None).unwrap().found);
}

#[tokio::test]
async fn search_orders_by_bm25_and_explains_the_arithmetic() {
    let dir = TempDir::new().unwrap();
    let engine = engine(&dir).await;
    engine
        .create_index("docs", &json!({"mappings": mapping()}))
        .await
        .unwrap();
    let params = write_params();
    for (id, title) in [
        ("1", "rust search engine"),
        ("2", "rust"),
        ("3", "search engine engine"),
    ] {
        engine
            .index_document("docs", Some(id), &json!({"title": title}), &params)
            .await
            .unwrap();
    }

    let response = search(
        &engine,
        "docs",
        json!({"query": {"match": {"title": "rust search"}}, "explain": true}),
    );
    let hits = response["hits"]["hits"].as_array().unwrap();
    assert_eq!(ids(&response), vec!["1", "2", "3"], "{response}");

    let idf: f64 = (1.0_f64 + (3.0 - 2.0 + 0.5) / (2.0 + 0.5)).ln();
    let avgdl = 7.0 / 3.0;
    let tf_norm = |len: f64| 2.2 / (1.0 + 1.2 * (0.25 + 0.75 * len / avgdl));
    let expected = 2.0 * idf * tf_norm(3.0);
    let score = hits[0]["_score"].as_f64().unwrap();
    assert!((score - expected).abs() < 1e-4, "{score} vs {expected}");

    // A single-term query exposes the exact BM25 tree: idf and tf as leaves.
    let response = search(
        &engine,
        "docs",
        json!({"query": {"match": {"title": "rust"}}, "explain": true}),
    );
    assert_eq!(ids(&response), vec!["2", "1"], "{response}");
    let hit = &response["hits"]["hits"][1];
    let single = idf * tf_norm(3.0);
    let score = hit["_score"].as_f64().unwrap();
    assert!((score - single).abs() < 1e-4, "{score} vs {single}");

    let explanation = &hit["_explanation"];
    assert!((explanation["value"].as_f64().unwrap() - score).abs() < 1e-6);
    let details = explanation["details"].as_array().unwrap();
    assert!((details[0]["value"].as_f64().unwrap() - idf).abs() < 1e-6);
    assert!((details[1]["value"].as_f64().unwrap() - tf_norm(3.0)).abs() < 1e-6);
}

#[tokio::test]
async fn match_phrase_uses_real_positions() {
    let dir = TempDir::new().unwrap();
    let engine = engine(&dir).await;
    engine
        .create_index("docs", &json!({"mappings": mapping()}))
        .await
        .unwrap();
    let params = write_params();
    engine
        .index_document(
            "docs",
            Some("1"),
            &json!({"title": "the quick brown fox"}),
            &params,
        )
        .await
        .unwrap();
    engine
        .index_document(
            "docs",
            Some("2"),
            &json!({"title": "quick fox brown"}),
            &params,
        )
        .await
        .unwrap();

    let phrase = |query: &str| {
        search(
            &engine,
            "docs",
            json!({"query": {"match_phrase": {"title": query}}}),
        )
    };
    assert_eq!(ids(&phrase("quick brown")), vec!["1"]);
    assert!(ids(&phrase("brown quick")).is_empty());
    // Doc 1 has brown then fox; doc 2 has fox then brown.
    assert_eq!(ids(&phrase("brown fox")), vec!["1"]);
    // Doc 1 has "quick ... engine" but not adjacent.
    assert!(ids(&phrase("quick engine")).is_empty());    assert_eq!(
        ids(&search(
            &engine,
            "docs",
            json!({"query": {"match_phrase": {"title": {"query": "quick fox", "slop": 0}}}})
        )),
        vec!["2"]
    );
}

#[tokio::test]
async fn pagination_is_disjoint_and_complete_and_source_filtering_applies() {
    let dir = TempDir::new().unwrap();
    let engine = engine(&dir).await;
    engine
        .create_index("docs", &json!({"mappings": mapping()}))
        .await
        .unwrap();
    let params = write_params();
    for (id, title) in [("1", "a"), ("2", "b"), ("3", "c")] {
        engine
            .index_document(
                "docs",
                Some(id),
                &json!({"title": title, "status": "x", "n": 7}),
                &params,
            )
            .await
            .unwrap();
    }

    let page = |from: u32, size: u32, source: Value| {
        search(
            &engine,
            "docs",
            json!({
                "from": from,
                "size": size,
                "sort": [{"_doc": "asc"}],
                "_source": source,
            }),
        )
    };
    let first = page(0, 2, json!({"includes": ["title"]}));
    let second = page(2, 2, json!({"includes": ["title"]}));
    assert_eq!(ids(&first), vec!["1", "2"]);
    assert_eq!(ids(&second), vec!["3"]);
    assert_eq!(first["hits"]["total"]["value"], 3);
    for hit in first["hits"]["hits"].as_array().unwrap() {
        let source = hit["_source"].as_object().unwrap();
        assert_eq!(source.len(), 1, "{source:?}");
        assert!(source.contains_key("title"));
    }

    let all = search(&engine, "docs", json!({"size": 10, "_source": true}));
    let source = &all["hits"]["hits"][0]["_source"];
    assert_eq!(source["status"], "x");
    assert_eq!(source["n"], 7);
}

#[tokio::test]
async fn ordinary_search_page_retains_only_the_result_window() {
    let dir = TempDir::new().unwrap();
    let engine = engine(&dir).await;
    engine
        .create_index("docs", &json!({"mappings": mapping()}))
        .await
        .unwrap();
    let params = write_params();
    for i in 0..24 {
        engine
            .index_document(
                "docs",
                Some(&format!("d{i:02}")),
                &json!({"title": "page", "status": format!("s{i:02}"), "n": i}),
                &params,
            )
            .await
            .unwrap();
    }

    crate::query::collect::begin_page_retention_tracking();
    let page = search(
        &engine,
        "docs",
        json!({
            "from": 5,
            "size": 3,
            "sort": [{"n": "asc"}],
            "_source": false,
        }),
    );
    let peak = crate::query::collect::page_retained_peak();
    assert!(
        peak <= 8,
        "ordinary search retained {peak} candidates for a from+size window of 8"
    );
    assert!(peak > 0, "page retention hook did not observe the search");
    assert_eq!(page["hits"]["total"]["value"], 24);
    assert_eq!(ids(&page), vec!["d05", "d06", "d07"]);

    let first = search(
        &engine,
        "docs",
        json!({
            "size": 4,
            "sort": [{"n": "asc"}],
            "_source": false,
        }),
    );
    let marker = first["hits"]["hits"][3]["sort"].clone();
    let second = search(
        &engine,
        "docs",
        json!({
            "size": 4,
            "sort": [{"n": "asc"}],
            "search_after": marker,
            "_source": false,
        }),
    );
    assert_eq!(ids(&first), vec!["d00", "d01", "d02", "d03"]);
    assert_eq!(ids(&second), vec!["d04", "d05", "d06", "d07"]);
    assert_eq!(second["hits"]["total"]["value"], 24);
}

#[tokio::test]
async fn terms_and_date_histogram_counts_are_exact() {
    let dir = TempDir::new().unwrap();
    let engine = engine(&dir).await;
    engine
        .create_index("docs", &json!({"mappings": mapping()}))
        .await
        .unwrap();
    let params = write_params();
    for (id, status, when) in [
        ("1", "a", "2024-01-01T00:00:00Z"),
        ("2", "a", "2024-01-01T00:00:30Z"),
        ("3", "b", "2024-01-01T00:02:00Z"),
    ] {
        engine
            .index_document(
                "docs",
                Some(id),
                &json!({"title": "x", "status": status, "when": when}),
                &params,
            )
            .await
            .unwrap();
    }

    let terms = search(
        &engine,
        "docs",
        json!({
            "size": 0,
            "aggs": {"by_status": {"terms": {"field": "status"}}}
        }),
    );
    let buckets = terms["aggregations"]["by_status"]["buckets"]
        .as_array()
        .unwrap();
    assert_eq!(buckets.len(), 2, "{terms}");
    assert_eq!(buckets[0]["key"], "a");
    assert_eq!(buckets[0]["doc_count"], 2);
    assert_eq!(buckets[1]["key"], "b");
    assert_eq!(buckets[1]["doc_count"], 1);

    let histogram = search(
        &engine,
        "docs",
        json!({
            "size": 0,
            "aggs": {"per_minute": {"date_histogram": {
                "field": "when", "fixed_interval": "1m"
            }}}
        }),
    );
    let buckets = histogram["aggregations"]["per_minute"]["buckets"]
        .as_array()
        .unwrap();
    assert_eq!(buckets.len(), 2, "{histogram}");
    assert_eq!(buckets[0]["key"], 1_704_067_200_000i64);
    assert_eq!(buckets[0]["doc_count"], 2);
    assert_eq!(buckets[1]["key"], 1_704_067_320_000i64);
    assert_eq!(buckets[1]["doc_count"], 1);
    assert_eq!(buckets[0]["key_as_string"], "2024-01-01T00:00:00.000Z");
}

#[tokio::test]
async fn an_acked_write_is_visible_after_recovery() {
    let dir = TempDir::new().unwrap();
    let catalog = catalog();
    let engine = open(&dir, Arc::clone(&catalog)).await;
    engine
        .create_index("crash", &json!({"mappings": mapping()}))
        .await
        .unwrap();
    let metadata = engine.index("crash").unwrap().metadata();

    let mut params = write_params();
    params.refresh = RefreshPolicy::False;
    let acked = engine
        .index_document(
            "crash",
            Some("a"),
            &json!({"title": "durable before refresh"}),
            &params,
        )
        .await
        .unwrap();
    assert_eq!(acked.seq_no, 0);
    let paths = engine.shard_paths(metadata.uuid, metadata.uuid, 0);

    // No refresh, no flush: simulate a crash by dropping the live engine.
    drop(engine);
    let recovered = crate::store::recovery::recover_shard(
        paths,
        metadata.uuid,
        0,
        SyncMode::Fdatasync,
        "node-1",
    )
    .await
    .expect("recovery succeeds");
    assert!(
        recovered.report.recovered_records >= 1,
        "{:?}",
        recovered.report
    );

    let reopened = open(&dir, catalog).await;
    let document = reopened.get_document("crash", "a", None).unwrap();
    assert!(document.found);
    assert_eq!(document.version, 1);
    assert_eq!(document.seq_no, 0);
    assert_eq!(document.source.unwrap()["title"], "durable before refresh");
    assert_eq!(
        ids(&search(&reopened, "crash", json!({"size": 5}))),
        vec!["a"]
    );
}

/// `T229`: a bulk request pays **one** durability flush per shard, and each item
/// is still only answered after its own record is durable.
#[tokio::test]
async fn a_bulk_request_pays_one_durability_flush() {
    let dir = TempDir::new().unwrap();
    let engine = engine(&dir).await;
    engine
        .create_index(
            "bulkflush",
            &json!({"settings": {"number_of_shards": 1}, "mappings": mapping()}),
        )
        .await
        .unwrap();
    let wal = Arc::clone(engine.index("bulkflush").unwrap().primary().wal());
    let fsyncs = || {
        wal.metrics()
            .wal_fsync_total
            .load(std::sync::atomic::Ordering::Relaxed)
    };

    // One warm-up request learns the mapping; the timed one must not grow it.
    let mut body = Vec::new();
    let docs = 1000;
    for doc in 0..docs {
        body.extend_from_slice(
            format!("{{\"index\":{{\"_id\":\"d{doc}\"}}}}\n{{\"n\":{doc}}}\n").as_bytes(),
        );
    }
    let before = fsyncs();
    let response = engine
        .bulk(Some("bulkflush"), &body, RefreshPolicy::False, None)
        .await
        .unwrap();
    let paid = fsyncs() - before;

    assert!(!response.errors(), "every item succeeds: {response:?}");
    assert_eq!(response.items.len(), docs);
    assert_eq!(
        paid, 1,
        "{docs} documents must cost one durability flush, paid {paid}"
    );
    assert!(
        wal.durable_lsn() >= docs as u64,
        "the whole batch is durable when the bulk returns"
    );

    // Every acknowledged document is in the WAL the ack came from: a crash right
    // after the response loses nothing.
    let replayed = wal.replay_all().await.unwrap();
    assert!(replayed.len() >= docs);
}

/// A rejected item never poisons its neighbours and contributes no WAL record,
/// while the good items still share the one flush.
#[tokio::test]
async fn a_bulk_request_keeps_items_independent_and_flushes_once() {
    let dir = TempDir::new().unwrap();
    let engine = engine(&dir).await;
    engine
        .create_index(
            "bulkind",
            &json!({"settings": {"number_of_shards": 1}, "mappings": mapping()}),
        )
        .await
        .unwrap();
    let wal = Arc::clone(engine.index("bulkind").unwrap().primary().wal());
    let fsyncs = || {
        wal.metrics()
            .wal_fsync_total
            .load(std::sync::atomic::Ordering::Relaxed)
    };
    let before_lsn = wal.next_lsn();
    let before_fsyncs = fsyncs();

    let body = "{\"index\":{\"_id\":\"a\"}}\n{\"n\":1}\n\
                {\"create\":{\"_id\":\"a\"}}\n{\"n\":2}\n\
                {\"index\":{\"_id\":\"c\"}}\n{\"n\":3}\n";
    let response = engine
        .bulk(Some("bulkind"), body.as_bytes(), RefreshPolicy::False, None)
        .await
        .unwrap();

    assert_eq!(response.items.len(), 3);
    assert!(response.errors(), "the numeric item fails");
    assert_eq!(response.items[0].status, 201);
    assert_eq!(response.items[1].status, 409, "{:?}", response.items[1].error);
    assert_eq!(
        response.items[1].error.as_ref().unwrap()["type"],
        json!("version_conflict_engine_exception")
    );
    assert_eq!(response.items[2].status, 201);
    assert_eq!(
        fsyncs() - before_fsyncs,
        1,
        "the two good items share one flush"
    );
    assert_eq!(
        wal.next_lsn() - before_lsn,
        2,
        "the refused item contributed no WAL record"
    );
    // The refresh that makes the docs searchable is a separate durability event,
    // so it is measured after the bulk's own flush was counted.
    engine.refresh_index("bulkind").await.unwrap();
    assert_eq!(
        ids(&search(&engine, "bulkind", json!({"size": 5}))),
        vec!["a", "c"]
    );
}
