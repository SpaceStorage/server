//! MongoDB conformance (`026`) — honest refusals (US8: T090–T093).
//!
//! Every probe asserts the named refusal (`not_supported:<name>`) and that the
//! catalog did not change. Fields outside the closed lists are tolerated.

mod support;

use std::collections::HashMap;

use spacestorage_handler_mongodb::bson::{Bson, Document, doc};
use support::mongodb_live::{MongoConn, MongoLab};

async fn authenticated_lab() -> (MongoLab, MongoConn) {
    let lab = MongoLab::start().await;
    let mut conn = lab.connect().await;
    conn.authenticate("demo", "demo", "admin").await;
    (lab, conn)
}

fn ok(reply: &Document) {
    assert_eq!(reply.get_f64("ok").unwrap_or(0.0), 1.0, "{reply:?}");
}

fn errmsg(reply: &Document) -> &str {
    reply.get_str("errmsg").expect("errmsg")
}

fn catalog_snapshot(lab: &MongoLab) -> HashMap<(String, String), u64> {
    let cat = lab.catalog.read().unwrap();
    cat.list()
        .map(|container| {
            (
                (
                    container.namespace.as_str().to_string(),
                    container.name.as_str().to_string(),
                ),
                cat.logical_usage(container.id).1,
            )
        })
        .collect()
}

/// Assert a refusal that names `name` and left the catalog untouched.
fn refused(reply: &Document, name: &str) {
    assert_eq!(reply.get_f64("ok").unwrap_or(0.0), 0.0, "{reply:?}");
    assert_eq!(errmsg(reply), format!("not_supported:{name}"), "{reply:?}");
}

async fn assert_refused(
    lab: &MongoLab,
    conn: &mut MongoConn,
    db: &str,
    body: Document,
    name: &str,
) {
    let before = catalog_snapshot(lab);
    let reply = conn.command(db, body).await;
    refused(&reply, name);
    assert_eq!(catalog_snapshot(lab), before, "refusal {name} changed the catalog");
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

/// MDB-NO-001 / FR-MDB-012/090/092: topology, sharding, transactions and
/// change streams refuse by name with no state change.
#[tokio::test]
async fn topology_and_txn() {
    let (lab, mut conn) = authenticated_lab().await;
    conn.insert_one("demo", "guard", doc! { "_id": 1i32 }).await;

    for (db, body, name) in [
        ("admin", doc! { "replSetInitiate": {} }, "replSetInitiate"),
        ("admin", doc! { "replSetGetStatus": 1i32 }, "replSetGetStatus"),
        ("admin", doc! { "replSetReconfig": {} }, "replSetReconfig"),
        ("admin", doc! { "addShard": "host:27017" }, "addShard"),
        ("admin", doc! { "removeShard": "shard0" }, "removeShard"),
        (
            "admin",
            doc! { "shardCollection": "demo.guard", "key": { "_id": 1i32 } },
            "shardCollection",
        ),
        (
            "admin",
            doc! { "moveChunk": "demo.guard", "find": { "_id": 1i32 } },
            "moveChunk",
        ),
        ("demo", doc! { "startTransaction": 1i32 }, "startTransaction"),
        ("demo", doc! { "commitTransaction": 1i32 }, "commitTransaction"),
        ("demo", doc! { "abortTransaction": 1i32 }, "abortTransaction"),
        ("demo", doc! { "watch": "guard" }, "watch"),
    ] {
        assert_refused(&lab, &mut conn, db, body, name).await;
    }

    // Tailable cursors and change-stream stages: same closure, no scan.
    let before = catalog_snapshot(&lab);
    let tailable = conn
        .command(
            "demo",
            doc! { "find": "guard", "filter": {}, "tailable": true },
        )
        .await;
    refused(&tailable, "tailable");
    let await_data = conn
        .command(
            "demo",
            doc! { "aggregate": "guard", "pipeline": [], "cursor": {}, "awaitData": true },
        )
        .await;
    refused(&await_data, "awaitData");
    let change_stream = conn
        .command(
            "demo",
            doc! {
                "aggregate": "guard",
                "pipeline": [ { "$changeStream": {} } ],
                "cursor": {},
            },
        )
        .await;
    assert_eq!(change_stream.get_f64("ok").unwrap_or(0.0), 0.0);
    assert_eq!(errmsg(&change_stream), "not_supported:$changeStream");
    assert_eq!(catalog_snapshot(&lab), before);
}

/// MDB-NO-002 / FR-MDB-006/093: driver metadata is ignored; `lsid` and
/// transaction fields refuse by name (`030` protocol-mapping).
#[tokio::test]
async fn request_fields() {
    let (lab, mut conn) = authenticated_lab().await;
    let before = catalog_snapshot(&lab);

    let with_lsid = conn
        .command_with_sequences(
            "demo",
            doc! { "insert": "fields", "lsid": { "id": "session" } },
            vec![("documents".to_string(), vec![doc! { "_id": 1i32 }])],
        )
        .await;
    assert_eq!(with_lsid.get_f64("ok").unwrap_or(0.0), 0.0, "{with_lsid:?}");
    assert_eq!(errmsg(&with_lsid), "not_supported:lsid");
    assert_eq!(catalog_snapshot(&lab), before);

    // Ignored driver metadata does not suppress the command.
    for metadata in [
        doc! { "$readPreference": { "mode": "primary" } },
        doc! { "comment": "a comment" },
        doc! { "client": { "driver": { "name": "test" } } },
        doc! { "helloOk": true },
        doc! { "apiVersion": "1" },
        doc! { "apiStrict": true },
        doc! { "apiDeprecationErrors": false },
    ] {
        let mut body = doc! { "insert": "fields" };
        for (key, value) in metadata {
            body.insert(key, value);
        }
        let reply = conn
            .command_with_sequences(
                "demo",
                body,
                vec![("documents".to_string(), vec![doc! { "_id": 2i32 }])],
            )
            .await;
        ok(&reply);
    }

    for field in [
        "txnNumber",
        "autocommit",
        "startTransaction",
        "commitTransaction",
        "abortTransaction",
        "$clusterTime",
        "clusterTime",
        "gossipClusterTime",
        "signature",
        "operationTime",
    ] {
        let before = catalog_snapshot(&lab);
        let mut body = doc! { "insert": "fields" };
        body.insert(field, Bson::Int64(1));
        let reply = conn
            .command_with_sequences(
                "demo",
                body,
                vec![("documents".to_string(), vec![doc! { "_id": 3i32 }])],
            )
            .await;
        refused(&reply, field);
        assert_eq!(catalog_snapshot(&lab), before, "{field} changed the catalog");
    }

    // An ignored field in the same message never suppresses a named refusal.
    let mixed = conn
        .command_with_sequences(
            "demo",
            doc! {
                "insert": "fields",
                "lsid": { "id": "session" },
                "txnNumber": 1i64,
                "comment": "ignored",
            },
            vec![("documents".to_string(), vec![doc! { "_id": 4i32 }])],
        )
        .await;
    refused(&mixed, "lsid");

    let after = conn
        .command(
            "demo",
            doc! { "find": "fields", "filter": { "_id": { "$in": [3i32, 4i32] } } },
        )
        .await;
    assert!(first_batch(&after).is_empty(), "{after:?}");
}

/// MDB-NO-002 / FR-MDB-091/094/095: JS and user/role administration refuse;
/// GridFS names are ordinary user collections.
#[tokio::test]
async fn admin_and_js() {
    let (lab, mut conn) = authenticated_lab().await;
    conn.insert_one("demo", "js", doc! { "_id": 1i32, "a": 1i32 })
        .await;

    let where_reply = conn
        .command(
            "demo",
            doc! { "find": "js", "filter": { "$where": "this.a > 0" } },
        )
        .await;
    assert_eq!(where_reply.get_f64("ok").unwrap_or(0.0), 0.0);
    assert_eq!(errmsg(&where_reply), "not_supported:$where");
    let function_reply = conn
        .command(
            "demo",
            doc! { "find": "js", "filter": { "a": { "$function": { "body": "1", "args": [], "lang": "js" } } } },
        )
        .await;
    assert_eq!(function_reply.get_f64("ok").unwrap_or(0.0), 0.0);
    assert_eq!(errmsg(&function_reply), "not_supported:$function");
    let accumulator_reply = conn
        .command(
            "demo",
            doc! {
                "aggregate": "js",
                "pipeline": [ { "$group": { "_id": Bson::Null, "x": { "$accumulator": { "init": "0", "accumulate": "1", "accumulateArgs": [], "merge": "1", "lang": "js" } } } } ],
                "cursor": {},
            },
        )
        .await;
    assert_eq!(accumulator_reply.get_f64("ok").unwrap_or(0.0), 0.0);
    assert_eq!(errmsg(&accumulator_reply), "not_supported:$accumulator");

    assert_refused(
        &lab,
        &mut conn,
        "demo",
        doc! { "mapReduce": "js", "map": "function(){}", "reduce": "function(){}" },
        "mapReduce",
    )
    .await;
    assert_refused(&lab, &mut conn, "demo", doc! { "eval": "1" }, "eval").await;
    assert_refused(
        &lab,
        &mut conn,
        "admin",
        doc! { "createUser": "u", "pwd": "p", "roles": [] },
        "createUser",
    )
    .await;
    assert_refused(
        &lab,
        &mut conn,
        "admin",
        doc! { "updateUser": "u", "pwd": "p" },
        "updateUser",
    )
    .await;
    assert_refused(
        &lab,
        &mut conn,
        "admin",
        doc! { "rolesInfo": 1i32 },
        "rolesInfo",
    )
    .await;

    // `getLog` is the documented exception to the blanket refusal list (T109):
    // `startupWarnings` returns an honest empty log, other names still refuse,
    // and nothing in either case touches the catalog.
    let before_log = catalog_snapshot(&lab);
    let startup = conn
        .command("admin", doc! { "getLog": "startupWarnings" })
        .await;
    ok(&startup);
    assert!(
        startup.get_array("log").unwrap().is_empty(),
        "startupWarnings fabricates no entries: {startup:?}"
    );
    let other_log = conn.command("admin", doc! { "getLog": "global" }).await;
    refused(&other_log, "getLog");
    assert_eq!(catalog_snapshot(&lab), before_log);

    // An unauthenticated session keeps `unauthorized:admin` for the same call.
    let mut anonymous = lab.connect().await;
    let anonymous_log = anonymous
        .command("admin", doc! { "getLog": "startupWarnings" })
        .await;
    assert_eq!(anonymous_log.get_i32("code").unwrap_or(0), 13, "{anonymous_log:?}");
    assert_eq!(errmsg(&anonymous_log), "unauthorized:admin");

    // A geospatial index key refuses by name and leaves the index set alone.
    let before = catalog_snapshot(&lab);
    let geo = conn
        .command(
            "demo",
            doc! {
                "createIndexes": "js",
                "indexes": [ { "key": { "loc": "2dsphere" }, "name": "loc_2dsphere" } ],
            },
        )
        .await;
    refused(&geo, "2dsphere");
    assert_eq!(catalog_snapshot(&lab), before);
    let indexes = conn.command("demo", doc! { "listIndexes": "js" }).await;
    ok(&indexes);
    let batch = first_batch(&indexes);
    let names: Vec<&str> = batch
        .iter()
        .filter_map(|document| document.get_str("name").ok())
        .collect();
    assert_eq!(names, vec!["_id_"], "{indexes:?}");

    // GridFS names are ordinary user collections with ordinary CRUD.
    let inserted = conn
        .insert_one(
            "demo",
            "fs.files",
            doc! { "_id": "file-1", "filename": "a.txt", "length": 5i32 },
        )
        .await;
    ok(&inserted);
    conn.insert_one(
        "demo",
        "fs.chunks",
        doc! { "_id": "chunk-1", "files_id": "file-1", "n": 0i32, "data": Bson::Binary(spacestorage_handler_mongodb::bson::Binary { subtype: spacestorage_handler_mongodb::bson::spec::BinarySubtype::Generic, bytes: b"hello".to_vec() }) },
    )
    .await;
    let files = conn.find_all("demo", "fs.files").await;
    assert_eq!(first_batch(&files).len(), 1);
    let chunks = conn.find_all("demo", "fs.chunks").await;
    assert_eq!(first_batch(&chunks).len(), 1);

    let updated = conn
        .command_with_sequences(
            "demo",
            doc! { "update": "fs.files" },
            vec![(
                "updates".to_string(),
                vec![doc! { "q": { "_id": "file-1" }, "u": { "$set": { "length": 6i32 } } }],
            )],
        )
        .await;
    ok(&updated);
    let deleted = conn
        .command_with_sequences(
            "demo",
            doc! { "delete": "fs.chunks" },
            vec![("deletes".to_string(), vec![doc! { "q": { "_id": "chunk-1" }, "limit": 1i32 }])],
        )
        .await;
    ok(&deleted);
    assert_eq!(deleted.get_i32("n").unwrap(), 1);
}

/// MDB-NO-001 / FR-MDB-090/103: `local.oplog.rs` is refused by name even for a
/// principal bound to `local`, so an oplog read can never be a silent
/// empty-cursor success (T110). Other `local` collections stay ordinary.
#[tokio::test]
async fn local_oplog_refused() {
    let lab = MongoLab::start_with_auth(
        spacestorage_handler_mongodb::MongoDbAuth::bootstrap("localuser", "pw", &["local"]),
    )
    .await;
    let mut conn = lab.connect().await;
    conn.authenticate("localuser", "pw", "local").await;

    let before = catalog_snapshot(&lab);
    for body in [
        doc! { "find": "oplog.rs", "filter": {} },
        doc! { "aggregate": "oplog.rs", "pipeline": [], "cursor": {} },
        doc! { "explain": { "find": "oplog.rs", "filter": {} }, "verbosity": "queryPlanner" },
        doc! {
            "explain": { "aggregate": "oplog.rs", "pipeline": [], "cursor": {} },
            "verbosity": "queryPlanner"
        },
    ] {
        let copy = body.clone();
        let reply = conn.command("local", body).await;
        refused(&reply, "oplog");
        assert!(
            reply.get_document("cursor").is_err(),
            "no cursor on an oplog refusal ({copy:?}): {reply:?}"
        );
        assert!(
            reply.get("firstBatch").is_none(),
            "no firstBatch on an oplog refusal ({copy:?}): {reply:?}"
        );
    }
    assert_eq!(catalog_snapshot(&lab), before, "oplog refusal changed the catalog");

    // `local` is still an ordinary database for every other collection name.
    let ordinary = conn
        .command("local", doc! { "find": "not_oplog", "filter": {} })
        .await;
    ok(&ordinary);
    assert!(first_batch(&ordinary).is_empty(), "{ordinary:?}");
}
