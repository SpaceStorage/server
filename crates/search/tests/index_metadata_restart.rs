//! `T053b`: index metadata round-trips through `ContainerCatalog` rows and the
//! catalog wins over a stale `meta.json` after a restart.

use std::sync::{Arc, RwLock};

use serde_json::{json, Value};
use tempfile::TempDir;

use spacestorage_search::index::IndexEngine;
use spacestorage_search::SearchOptions;
use spacestorage_storage::SyncMode;
use spacestorage_types::ContainerCatalog;

fn catalog() -> Arc<RwLock<ContainerCatalog>> {
    Arc::new(RwLock::new(ContainerCatalog::complete_product()))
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

fn mapping() -> Value {
    json!({
        "properties": {
            "title": {"type": "text"},
            "status": {"type": "keyword"},
            "price": {"type": "double"}
        }
    })
}

#[tokio::test]
async fn settings_mapping_and_aliases_survive_a_restart() {
    let dir = TempDir::new().unwrap();
    let catalog = catalog();
    let engine = open(&dir, Arc::clone(&catalog)).await;

    engine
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
    let before = engine.get_index("orders").expect("get");

    drop(engine);

    let engine = open(&dir, Arc::clone(&catalog)).await;
    let after = engine.get_index("orders").expect("get after restart");
    assert_eq!(
        before["settings"].to_string(),
        after["settings"].to_string(),
        "settings are byte-identical: {before} vs {after}"
    );
    assert_eq!(
        before["mappings"].to_string(),
        after["mappings"].to_string(),
        "mappings are byte-identical"
    );
    assert_eq!(
        before["aliases"].to_string(),
        after["aliases"].to_string(),
        "aliases are byte-identical"
    );
    assert!(!engine.index("orders").unwrap().metadata().needs_reindex);
}

#[tokio::test]
async fn the_catalog_wins_over_a_stale_meta_mirror() {
    let dir = TempDir::new().unwrap();
    let catalog = catalog();
    let engine = open(&dir, Arc::clone(&catalog)).await;

    engine
        .create_index(
            "orders",
            &json!({
                "settings": {"number_of_shards": 1},
                "mappings": mapping(),
                "aliases": {"orders_live": {}}
            }),
        )
        .await
        .expect("created");
    let metadata = engine.index("orders").unwrap().metadata();
    let expected = engine.get_index("orders").expect("get");
    drop(engine);

    let container = catalog
        .read()
        .expect("catalog lock")
        .list()
        .find(|container| container.name.as_str() == "orders")
        .map(|container| container.id)
        .expect("container exists");
    let mirror = dir
        .path()
        .join("ns/testns")
        .join(container.to_string())
        .join("search")
        .join(metadata.uuid.to_string())
        .join("meta.json");
    assert!(mirror.exists(), "mirror exists at {}", mirror.display());

    let mut stale: Value =
        serde_json::from_slice(&std::fs::read(&mirror).unwrap()).expect("mirror is JSON");
    stale["generation"] = json!(metadata.generation.saturating_add(10));
    std::fs::write(&mirror, serde_json::to_vec(&stale).unwrap()).unwrap();

    let engine = open(&dir, Arc::clone(&catalog)).await;
    let handle = engine.index("orders").expect("index opens");
    assert!(
        handle.metadata().needs_reindex,
        "the catalog generation wins and flags the shard"
    );
    let after = engine.get_index("orders").expect("get");
    assert_eq!(
        expected["mappings"].to_string(),
        after["mappings"].to_string(),
        "stale mirror never reaches the served metadata"
    );
    assert_eq!(after["settings"]["index"]["number_of_shards"], json!(1));
}
