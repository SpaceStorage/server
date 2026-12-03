//! `023` T198/T199: the transform page cursor really advances.
//!
//! A page is `_seq_no asc` strictly after the durable checkpoint, so the
//! executor can never repeat a page. These cases exercise the engine directly
//! (the HTTP surface is covered by `opensearch_pipeline.rs`).

use std::sync::{Arc, RwLock};

use serde_json::{json, Value};
use tempfile::TempDir;

use spacestorage_search::index::{IndexEngine, OpType, WriteParams};
use spacestorage_search::{SearchOptions, SyncMode};
use spacestorage_types::ContainerCatalog;

async fn engine(dir: &TempDir) -> IndexEngine {
    IndexEngine::open(
        SearchOptions::rooted_at(dir.path()),
        Arc::new(RwLock::new(ContainerCatalog::complete_product())),
        "testns",
        "node-1",
        SyncMode::Fdatasync,
    )
    .await
    .expect("engine opens")
}

async fn put(engine: &IndexEngine, index: &str, id: &str, body: Value) {
    let raw = serde_json::to_vec(&body).expect("serialize");
    engine
        .index_document_raw(index, Some(id), &body, &raw, &WriteParams {
            op_type: OpType::Index,
            refresh: spacestorage_search::index::RefreshPolicy::WaitFor,
            ..WriteParams::default()
        })
        .await
        .expect("indexed");
}

fn page_hits(page: &Value) -> (Vec<String>, Option<u64>) {
    let hits = page["hits"].as_array().expect("hits").clone();
    let ids = hits
        .iter()
        .map(|hit| hit["_id"].as_str().expect("_id").to_string())
        .collect();
    let highest = hits
        .iter()
        .filter_map(|hit| hit["_seq_no"].as_u64())
        .max();
    (ids, highest)
}

#[tokio::test]
async fn transform_page_cursor_is_strictly_after_the_checkpoint() {
    let dir = TempDir::new().unwrap();
    let engine = engine(&dir).await;
    engine
        .create_index("src", &json!({"mappings": {"properties": {"n": {"type": "integer"}}}}))
        .await
        .expect("created");
    for i in 0..5 {
        let body = json!({"n": i});
        put(&engine, "src", &format!("d{i}"), body).await;
    }

    let first = engine
        .transform_page("src", None, None, 2)
        .expect("first page");
    assert_eq!(page_hits(&first), (vec!["d0".to_string(), "d1".to_string()], Some(1)));

    let second = engine
        .transform_page("src", None, Some(1), 2)
        .expect("second page");
    assert_eq!(page_hits(&second), (vec!["d2".to_string(), "d3".to_string()], Some(3)));

    let third = engine
        .transform_page("src", None, Some(3), 2)
        .expect("third page");
    assert_eq!(page_hits(&third), (vec!["d4".to_string()], Some(4)));
}
