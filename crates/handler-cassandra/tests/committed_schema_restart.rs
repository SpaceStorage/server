//! T071: committed container metadata installs CQL schema without a local file.

use spacestorage_handler_cassandra::engine::{CassandraEngine, EngineConfig};
use spacestorage_handler_cassandra::exec::TableAccess;
use spacestorage_types::{
    ContainerDefinition, StorageModeChoice, container_id_for,
};

#[tokio::test]
async fn empty_local_schema_file_resolves_table_from_committed_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("cassandra");
    std::fs::create_dir_all(&root).unwrap();
    assert!(
        !root.join("schema.json").exists(),
        "test starts without a persisted schema file"
    );

    let config = EngineConfig::new(dir.path());
    let engine = CassandraEngine::open(config).await.unwrap();
    let record = spacestorage_types::ContainerDefinitionRecord::new(
        "demo",
        "t",
        container_id_for("demo", "t"),
        ContainerDefinition {
            type_name: "table".into(),
            mode: StorageModeChoice::Persistent,
            multi_active: false,
            schema: None,
            encryption: None,
        },
        "default",
    );
    engine
        .merge_committed_schema(&[record])
        .await
        .expect("merge committed schema");
    let schema = engine.schema();
    assert!(schema.table("demo", "t").is_some());
    assert!(engine.store("demo", "t").is_ok());
}