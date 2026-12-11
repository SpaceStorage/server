//! MongoDB conformance (`026`) — catalog, lifecycle, stats and explain
//! (US6: T076–T081).
//!
//! Every case drives the real `MongoDbHandler` over OP_MSG with an
//! authenticated SCRAM session. Catalog assertions read the shared
//! `ContainerCatalog` directly; behavior assertions go through the wire.

mod support;

use std::sync::{Arc, RwLock};

use spacestorage_handler_mongodb::bson::{Bson, Document, doc};
use spacestorage_handler_mongodb::MongoDbAuth;
use spacestorage_types::{ContainerCatalog, L3Model, StorageModeChoice};
use support::mongodb_live::{MongoConn, MongoLab};

async fn authenticated_lab() -> (MongoLab, MongoConn) {
    let lab = MongoLab::start().await;
    let mut conn = lab.connect().await;
    conn.authenticate("demo", "demo", "admin").await;
    (lab, conn)
}

fn first_batch(reply: &Document) -> Vec<Document> {
    reply
        .get_document("cursor")
        .expect("cursor reply")
        .get_array("firstBatch")
        .expect("firstBatch")
        .iter()
        .map(|value| value.as_document().cloned().expect("document batch item"))
        .collect()
}

fn names(reply: &Document) -> Vec<String> {
    let mut names: Vec<String> = first_batch(reply)
        .iter()
        .filter_map(|document| document.get_str("name").ok().map(str::to_string))
        .collect();
    names.sort();
    names
}

fn database_names(reply: &Document) -> Vec<String> {
    let mut names: Vec<String> = reply
        .get_array("databases")
        .expect("databases array")
        .iter()
        .map(|value| {
            value
                .as_document()
                .expect("database document")
                .get_str("name")
                .expect("database name")
                .to_string()
        })
        .collect();
    names.sort();
    names
}

fn ok(reply: &Document) {
    assert_eq!(reply.get_f64("ok").unwrap_or(0.0), 1.0, "{reply:?}");
}

fn code(reply: &Document) -> i32 {
    reply
        .get_i32("code")
        .or_else(|_| reply.get_i64("code").map(|value| value as i32))
        .unwrap_or_else(|_| panic!("expected code, got {reply:?}"))
}

fn errmsg(reply: &Document) -> &str {
    reply.get_str("errmsg").expect("errmsg")
}

fn int_field(document: &Document, field: &str) -> i64 {
    match document.get(field).unwrap_or_else(|| panic!("missing {field}")) {
        Bson::Int32(value) => *value as i64,
        Bson::Int64(value) => *value,
        other => panic!("expected an integer {field}, got {other:?}"),
    }
}

fn f64_field(document: &Document, field: &str) -> f64 {
    match document.get(field).unwrap_or_else(|| panic!("missing {field}")) {
        Bson::Int32(value) => *value as f64,
        Bson::Int64(value) => *value as f64,
        Bson::Double(value) => *value,
        other => panic!("expected a number {field}, got {other:?}"),
    }
}

/// MDB-CAT-001 / FR-MDB-080: cluster-scoped `listDatabases` is filtered by the
/// principal's namespace binding, not by the catalog's whole contents.
#[tokio::test]
async fn list_databases_scoped() {
    let catalog = Arc::new(RwLock::new(ContainerCatalog::complete_product()));
    {
        let mut cat = catalog.write().unwrap();
        cat.create(
            "gamma_ns",
            "secret",
            L3Model::DocumentStore,
            false,
            None,
            StorageModeChoice::Persistent,
        )
        .expect("seed unrelated database");
    }

    let alice = MongoLab::start_with_catalog(
        MongoDbAuth::bootstrap("alice", "alice-pw", &["alpha_ns", "admin"]),
        spacestorage_compat::LimitServices::built_in(),
        std::time::Duration::from_secs(30),
        Arc::clone(&catalog),
    )
    .await;
    let bob = MongoLab::start_with_catalog(
        MongoDbAuth::bootstrap("bob", "bob-pw", &["beta_ns", "admin"]),
        spacestorage_compat::LimitServices::built_in(),
        std::time::Duration::from_secs(30),
        Arc::clone(&catalog),
    )
    .await;

    let mut alice_conn = alice.connect().await;
    alice_conn.authenticate("alice", "alice-pw", "admin").await;
    let mut bob_conn = bob.connect().await;
    bob_conn.authenticate("bob", "bob-pw", "admin").await;

    alice_conn
        .insert_one("alpha_ns", "alpha", doc! { "_id": 1i32 })
        .await;
    bob_conn
        .insert_one("beta_ns", "beta", doc! { "_id": 1i32 })
        .await;

    // `$db` is `admin`; authorization comes from the command arguments, so a
    // principal bound to `admin` alone still sees only its own namespaces.
    let alice_reply = alice_conn
        .command("admin", doc! { "listDatabases": 1i32 })
        .await;
    ok(&alice_reply);
    assert_eq!(database_names(&alice_reply), vec!["alpha_ns"]);

    let bob_reply = bob_conn.command("admin", doc! { "listDatabases": 1i32 }).await;
    ok(&bob_reply);
    assert_eq!(database_names(&bob_reply), vec!["beta_ns"]);

    // `nameOnly` is honored: entries carry a name and no fabricated details.
    let name_only = alice_conn
        .command("admin", doc! { "listDatabases": 1i32, "nameOnly": true })
        .await;
    ok(&name_only);
    assert_eq!(database_names(&name_only), vec!["alpha_ns"]);
    let entry = name_only.get_array("databases").unwrap()[0]
        .as_document()
        .unwrap();
    assert!(entry.get("name").is_some());
    assert!(entry.get("sizeOnDisk").is_none());

    alice.shutdown();
    bob.shutdown();
}

/// MDB-CAT-002 / FR-MDB-030/031: `listCollections`, `create`, `drop`,
/// `dropDatabase`, and admin-scoped `renameCollection`; `__mdb.*` is hidden.
#[tokio::test]
async fn lifecycle() {
    let (lab, mut conn) = authenticated_lab().await;

    conn.insert_one("demo", "docs", doc! { "_id": "a", "n": 1i32 })
        .await;
    conn.command(
        "demo",
        doc! {
            "createIndexes": "docs",
            "indexes": [ { "key": { "n": 1i32 }, "name": "n_1" } ],
        },
    )
    .await;
    let listed = conn.command("demo", doc! { "listCollections": 1i32 }).await;
    ok(&listed);
    assert_eq!(names(&listed), vec!["docs"]);
    assert!(
        !names(&listed).iter().any(|name| name.starts_with("__mdb.")),
        "internal sidecar leaked into listCollections: {listed:?}"
    );

    // Default create is a persistent document_store container.
    let created = conn.command("demo", doc! { "create": "fresh" }).await;
    ok(&created);
    assert_eq!(
        lab.catalog
            .read()
            .unwrap()
            .describe("demo", "fresh")
            .unwrap()
            .model,
        L3Model::DocumentStore
    );
    let duplicate = conn.command("demo", doc! { "create": "fresh" }).await;
    assert_eq!(code(&duplicate), 48, "{duplicate:?}");
    assert_eq!(errmsg(&duplicate), "namespace_exists:demo.fresh");

    // Reserved names stay server-internal.
    let reserved = conn.command("demo", doc! { "create": "__mdb.evil" }).await;
    assert_eq!(code(&reserved), 73, "{reserved:?}");

    // MongoDB-native create options are refused by name before create.
    let native = conn
        .command(
            "demo",
            doc! { "create": "ts", "timeseries": { "timeField": "t" } },
        )
        .await;
    assert_eq!(code(&native), 115, "{native:?}");
    assert!(errmsg(&native).contains("timeseries"), "{native:?}");
    let validate = conn
        .command(
            "demo",
            doc! { "create": "validated", "validator": { "a": { "$gt": 0i32 } } },
        )
        .await;
    assert_eq!(code(&validate), 115, "{validate:?}");
    assert!(errmsg(&validate).contains("validator"), "{validate:?}");
    assert!(lab.catalog.read().unwrap().describe("demo", "ts").is_err());
    assert!(lab
        .catalog
        .read()
        .unwrap()
        .describe("demo", "validated")
        .is_err());

    // A documented `type` that requires a schema is refused honestly.
    let typed = conn
        .command("demo", doc! { "create": "series", "type": "timeseries" })
        .await;
    assert_eq!(code(&typed), 115, "{typed:?}");
    assert_eq!(errmsg(&typed), "schema_required:timeseries");
    assert!(lab
        .catalog
        .read()
        .unwrap()
        .describe("demo", "series")
        .is_err());

    // Drop removes the collection and its index sibling; missing is a no-op.
    let dropped = conn.command("demo", doc! { "drop": "docs" }).await;
    ok(&dropped);
    assert!(lab.catalog.read().unwrap().describe("demo", "docs").is_err());
    assert!(lab
        .catalog
        .read()
        .unwrap()
        .describe("demo", "__mdb.idx.docs")
        .is_err());
    let dropped_again = conn.command("demo", doc! { "drop": "docs" }).await;
    ok(&dropped_again);

    // renameCollection is admin-scoped and renames the index sibling too.
    conn.insert_one("demo", "old_name", doc! { "_id": 7i32, "a": 1i32 })
        .await;
    conn.command(
        "demo",
        doc! {
            "createIndexes": "old_name",
            "indexes": [ { "key": { "a": 1i32 }, "name": "a_1" } ],
        },
    )
    .await;
    let renamed = conn
        .command(
            "admin",
            doc! {
                "renameCollection": "demo.old_name",
                "to": "demo.new_name",
            },
        )
        .await;
    ok(&renamed);
    assert!(lab
        .catalog
        .read()
        .unwrap()
        .describe("demo", "old_name")
        .is_err());
    assert!(lab
        .catalog
        .read()
        .unwrap()
        .describe("demo", "__mdb.idx.old_name")
        .is_err());
    let indexes = conn
        .command("demo", doc! { "listIndexes": "new_name" })
        .await;
    ok(&indexes);
    assert!(
        names(&indexes).contains(&"a_1".to_string()),
        "sibling index did not follow the rename: {indexes:?}"
    );
    let found = conn.find_all("demo", "new_name").await;
    assert_eq!(first_batch(&found).len(), 1);

    // A cross-database rename is refused by name; the source is untouched.
    // This principal is bound to both databases, so the refusal is the
    // cross-database rule rather than an authorization failure.
    let multi = MongoLab::start_with_catalog(
        MongoDbAuth::bootstrap("multi", "multi-pw", &["demo", "other", "admin"]),
        spacestorage_compat::LimitServices::built_in(),
        std::time::Duration::from_secs(30),
        Arc::clone(&lab.catalog),
    )
    .await;
    let mut multi_conn = multi.connect().await;
    multi_conn.authenticate("multi", "multi-pw", "admin").await;
    let cross = multi_conn
        .command(
            "admin",
            doc! {
                "renameCollection": "demo.new_name",
                "to": "other.new_name",
            },
        )
        .await;
    assert_eq!(code(&cross), 115, "{cross:?}");
    assert!(errmsg(&cross).contains("renameCollection"), "{cross:?}");
    assert!(lab
        .catalog
        .read()
        .unwrap()
        .describe("demo", "new_name")
        .is_ok());
    multi.shutdown();

    // Both sides must authorize: the `demo` principal may not move data into a
    // namespace it does not own.
    let unauthorized = conn
        .command(
            "admin",
            doc! {
                "renameCollection": "demo.new_name",
                "to": "elsewhere.new_name",
            },
        )
        .await;
    assert_eq!(unauthorized.get_f64("ok").unwrap_or(0.0), 0.0);
    assert!(
        ["13", "115"].contains(&code(&unauthorized).to_string().as_str()),
        "{unauthorized:?}"
    );

    // dropDatabase removes only what it reports, sidecars included.
    conn.insert_one("demo", "keep", doc! { "_id": 1i32 }).await;
    conn.insert_one("demo", "gone", doc! { "_id": 1i32 }).await;
    conn.command(
        "demo",
        doc! {
            "createIndexes": "gone",
            "indexes": [ { "key": { "x": 1i32 }, "name": "x_1" } ],
        },
    )
    .await;
    let dropped_db = conn.command("demo", doc! { "dropDatabase": 1i32 }).await;
    ok(&dropped_db);
    let dropped_collections: Vec<String> = dropped_db
        .get_array("droppedCollections")
        .expect("droppedCollections")
        .iter()
        .map(|value| value.as_str().expect("collection name").to_string())
        .collect();
    let mut reported = dropped_collections.clone();
    reported.sort();
    assert_eq!(reported, vec!["fresh", "gone", "keep", "new_name"]);
    assert!(dropped_collections.iter().all(|name| !name.starts_with("__mdb.")));
    let cat = lab.catalog.read().unwrap();
    assert!(cat.describe("demo", "keep").is_err());
    assert!(cat.describe("demo", "__mdb.idx.gone").is_err());

    lab.shutdown();
}

/// MDB-CAT-004 / FR-MDB-035: the closed existence semantics.
#[tokio::test]
async fn existence_semantics() {
    let (lab, mut conn) = authenticated_lab().await;

    conn.insert_one("demo", "existing", doc! { "_id": 1i32 })
        .await;
    let duplicate = conn.command("demo", doc! { "create": "existing" }).await;
    assert_eq!(code(&duplicate), 48, "{duplicate:?}");
    assert_eq!(first_batch(&conn.find_all("demo", "existing").await).len(), 1);

    // update / delete on a missing collection: zero affected, nothing created.
    let updated = conn
        .command_with_sequences(
            "demo",
            doc! { "update": "missing_update" },
            vec![(
                "updates".to_string(),
                vec![doc! { "q": { "_id": 1i32 }, "u": { "$set": { "a": 1i32 } } }],
            )],
        )
        .await;
    ok(&updated);
    assert_eq!(int_field(&updated, "n"), 0);
    assert_eq!(int_field(&updated, "nModified"), 0);
    let deleted = conn
        .command_with_sequences(
            "demo",
            doc! { "delete": "missing_delete" },
            vec![("deletes".to_string(), vec![doc! { "q": {}, "limit": 1i32 }])],
        )
        .await;
    ok(&deleted);
    assert_eq!(int_field(&deleted, "n"), 0);
    assert!(lab
        .catalog
        .read()
        .unwrap()
        .describe("demo", "missing_update")
        .is_err());
    assert!(lab
        .catalog
        .read()
        .unwrap()
        .describe("demo", "missing_delete")
        .is_err());

    // drop of a missing collection is a successful no-op.
    let dropped = conn.command("demo", doc! { "drop": "missing_drop" }).await;
    ok(&dropped);

    // find / aggregate on a missing collection return an empty success.
    let find = conn.find_all("demo", "missing_find").await;
    ok(&find);
    assert!(first_batch(&find).is_empty());
    let aggregate = conn
        .command(
            "demo",
            doc! {
                "aggregate": "missing_agg",
                "pipeline": [ { "$match": { "a": 1i32 } } ],
                "cursor": {},
            },
        )
        .await;
    ok(&aggregate);
    assert!(first_batch(&aggregate).is_empty());

    // listIndexes / collStats / dbStats on a missing collection are 26.
    let indexes = conn
        .command("demo", doc! { "listIndexes": "missing_indexes" })
        .await;
    assert_eq!(code(&indexes), 26, "{indexes:?}");
    let coll_stats = conn
        .command("demo", doc! { "collStats": "missing_stats" })
        .await;
    assert_eq!(code(&coll_stats), 26, "{coll_stats:?}");

    // A principal bound to `ghost` may address it, but it holds no container.
    let ghost = MongoLab::start_with_catalog(
        MongoDbAuth::bootstrap("ghost", "ghost-pw", &["ghost", "emptydb", "admin"]),
        spacestorage_compat::LimitServices::built_in(),
        std::time::Duration::from_secs(30),
        Arc::clone(&lab.catalog),
    )
    .await;
    {
        let mut cat = lab.catalog.write().unwrap();
        cat.create(
            "emptydb",
            "__mdb.idx.only",
            L3Model::KvStore,
            false,
            None,
            StorageModeChoice::Persistent,
        )
        .expect("seed sidecar-only database");
    }
    let mut ghost_conn = ghost.connect().await;
    ghost_conn.authenticate("ghost", "ghost-pw", "admin").await;

    let missing_db = ghost_conn.command("ghost", doc! { "dbStats": 1i32 }).await;
    assert_eq!(code(&missing_db), 26, "{missing_db:?}");

    // An existing database with no visible collections returns zero counters.
    let empty_db = ghost_conn
        .command("emptydb", doc! { "dbStats": 1i32 })
        .await;
    ok(&empty_db);
    assert_eq!(int_field(&empty_db, "collections"), 0);
    assert_eq!(int_field(&empty_db, "objects"), 0);
    assert_eq!(int_field(&empty_db, "dataSize"), 0);
    assert_eq!(int_field(&empty_db, "indexes"), 0);

    ghost.shutdown();
    lab.shutdown();
}

/// MDB-CAT-003 / FR-MDB-081: stats and explain reflect real state and never
/// fabricate replica or shard fields.
#[tokio::test]
async fn stats_honest() {
    let (lab, mut conn) = authenticated_lab().await;

    for id in 0..3i32 {
        conn.insert_one("demo", "stats", doc! { "_id": id, "a": id })
            .await;
    }
    conn.command(
        "demo",
        doc! {
            "createIndexes": "stats",
            "indexes": [ { "key": { "a": 1i32 }, "name": "a_1" } ],
        },
    )
    .await;

    let coll = conn.command("demo", doc! { "collStats": "stats" }).await;
    ok(&coll);
    assert_eq!(int_field(&coll, "count"), 3);
    let size = int_field(&coll, "size");
    assert!(size > 0, "{coll:?}");
    assert_eq!(int_field(&coll, "storageSize"), size);
    assert_eq!(int_field(&coll, "nindexes"), 2);
    for fabricated in ["shardName", "sharded", "capped", "setName", "replicaSet"] {
        assert!(coll.get(fabricated).is_none(), "{fabricated} fabricated: {coll:?}");
    }

    let db = conn.command("demo", doc! { "dbStats": 1i32 }).await;
    ok(&db);
    assert!(int_field(&db, "collections") >= 1);
    assert!(int_field(&db, "objects") >= 3);
    assert!(int_field(&db, "dataSize") >= size);
    assert_eq!(int_field(&db, "storageSize"), int_field(&db, "dataSize"));
    assert!(int_field(&db, "indexes") >= 2);
    for fabricated in ["shardName", "sharded", "capped", "setName", "replicaSet"] {
        assert!(db.get(fabricated).is_none(), "{fabricated} fabricated: {db:?}");
    }

    let explain_find = conn
        .command(
            "demo",
            doc! {
                "explain": { "find": "stats", "filter": { "a": 1i32 } },
            },
        )
        .await;
    ok(&explain_find);
    let planner = explain_find.get_document("queryPlanner").expect("queryPlanner");
    assert_eq!(planner.get_str("namespace").unwrap(), "demo.stats");
    assert!(!planner.get_bool("indexFilterSet").unwrap_or(true));
    let winning = planner.get_document("winningPlan").expect("winningPlan");
    assert_eq!(winning.get_str("stage").unwrap(), "IXSCAN");
    assert_eq!(winning.get_str("indexName").unwrap(), "a_1");
    for fabricated in ["shardName", "shards", "setName", "replicaSet"] {
        assert!(
            explain_find.get(fabricated).is_none(),
            "{fabricated} fabricated: {explain_find:?}"
        );
    }

    let explain_agg = conn
        .command(
            "demo",
            doc! {
                "explain": {
                    "aggregate": "stats",
                    "pipeline": [ { "$match": { "a": 1i32 } } ],
                    "cursor": {},
                },
            },
        )
        .await;
    ok(&explain_agg);
    let planner = explain_agg.get_document("queryPlanner").expect("queryPlanner");
    assert_eq!(planner.get_str("namespace").unwrap(), "demo.stats");
    let stage = planner
        .get_document("winningPlan")
        .expect("winningPlan")
        .get_str("stage")
        .expect("stage");
    assert!(stage == "IXSCAN" || stage == "COLLSCAN", "{explain_agg:?}");

    // Anything other than find/aggregate is a named refusal.
    let refused = conn
        .command("demo", doc! { "explain": { "count": "stats" } })
        .await;
    assert_eq!(code(&refused), 115, "{refused:?}");
    assert_eq!(errmsg(&refused), "not_supported:explain");

    lab.shutdown();
}

// Silence the unused helper warning if a future case drops it.
#[allow(dead_code)]
fn _size_field(document: &Document) -> f64 {
    f64_field(document, "avgObjSize")
}
