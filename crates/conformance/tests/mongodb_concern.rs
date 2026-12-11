//! MongoDB conformance (`026`) — write/read concern (US7: T082–T084, T087/T088).
//!
//! Every case drives the real `MongoDbHandler` over OP_MSG with an
//! authenticated SCRAM session. Quorum mapping is asserted through the
//! `writeConcern` reply and the refusal codes; durability through the real
//! catalog hooks.

mod support;

use std::sync::{Arc, Mutex};

use spacestorage_handler_mongodb::bson::{Document, doc};
use spacestorage_types::StorageModeChoice;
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

fn code(reply: &Document) -> i32 {
    reply
        .get_i32("code")
        .or_else(|_| reply.get_i64("code").map(|value| value as i32))
        .unwrap_or_else(|_| panic!("expected code, got {reply:?}"))
}

fn errmsg(reply: &Document) -> &str {
    reply.get_str("errmsg").expect("errmsg")
}

fn concern_of(reply: &Document) -> &Document {
    reply.get_document("writeConcern").expect("writeConcern")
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

async fn insert(conn: &mut MongoConn, collection: &str, documents: Vec<Document>, body: Document) -> Document {
    let mut command = doc! { "insert": collection };
    for (key, value) in body {
        command.insert(key, value);
    }
    conn.command_with_sequences(
        "demo",
        command,
        vec![("documents".to_string(), documents)],
    )
    .await
}

/// MDB-CON-001 / FR-MDB-040/041: the default is clamped and reported; an
/// explicit unsatisfiable `w` refuses before the put.
#[tokio::test]
async fn write_concern() {
    let (_lab, mut conn) = authenticated_lab().await;

    // Omitted `w`: product default TWO clamped to the live count, reported.
    let default = insert(&mut conn, "wc", vec![doc! { "_id": 1i32 }], doc! {}).await;
    ok(&default);
    let concern = concern_of(&default);
    assert_eq!(concern.get_i32("w").unwrap(), 1);
    assert_eq!(concern.get_i32("wtimeout").unwrap(), 0);
    assert_eq!(concern.get_str("provenance").unwrap(), "customDefault");
    assert_eq!(concern.get_bool("clamped").unwrap(), true);

    // Explicit satisfiable values are reported as client supplied.
    let one = insert(
        &mut conn,
        "wc",
        vec![doc! { "_id": 2i32 }],
        doc! { "writeConcern": { "w": 1i32 } },
    )
    .await;
    ok(&one);
    let concern = concern_of(&one);
    assert_eq!(concern.get_i32("w").unwrap(), 1);
    assert_eq!(concern.get_str("provenance").unwrap(), "clientSupplied");
    assert!(concern.get("clamped").is_none(), "{concern:?}");

    let majority = insert(
        &mut conn,
        "wc",
        vec![doc! { "_id": 3i32 }],
        doc! { "writeConcern": { "w": "majority" } },
    )
    .await;
    ok(&majority);
    assert_eq!(concern_of(&majority).get_i32("w").unwrap(), 1);

    let all = insert(
        &mut conn,
        "wc",
        vec![doc! { "_id": 4i32 }],
        doc! { "writeConcern": { "w": "all" } },
    )
    .await;
    ok(&all);
    assert_eq!(concern_of(&all).get_i32("w").unwrap(), 1);

    // Explicit `w: 2` needs two replicas; only one is live. Nothing is written.
    let unsatisfiable = insert(
        &mut conn,
        "wc",
        vec![doc! { "_id": 99i32 }],
        doc! { "writeConcern": { "w": 2i32 } },
    )
    .await;
    assert_eq!(unsatisfiable.get_f64("ok").unwrap_or(0.0), 0.0);
    assert_eq!(code(&unsatisfiable), 100, "{unsatisfiable:?}");
    assert_eq!(errmsg(&unsatisfiable), "quorum_unsatisfiable:2");
    let found = conn
        .command(
            "demo",
            doc! { "find": "wc", "filter": { "_id": 99i32 } },
        )
        .await;
    assert!(first_batch(&found).is_empty());

    // `w: 0` and unknown tags are named refusals.
    let unacknowledged = insert(
        &mut conn,
        "wc",
        vec![doc! { "_id": 5i32 }],
        doc! { "writeConcern": { "w": 0i32 } },
    )
    .await;
    assert_eq!(code(&unacknowledged), 115, "{unacknowledged:?}");
    assert_eq!(errmsg(&unacknowledged), "not_supported:w0");
    let tagged = insert(
        &mut conn,
        "wc",
        vec![doc! { "_id": 6i32 }],
        doc! { "writeConcern": { "w": "east" } },
    )
    .await;
    assert_eq!(code(&tagged), 115, "{tagged:?}");
    assert_eq!(errmsg(&tagged), "not_supported:east");

    // update / delete / bulkWrite report the same concern.
    let update = conn
        .command_with_sequences(
            "demo",
            doc! { "update": "wc", "writeConcern": { "w": 1i32 } },
            vec![(
                "updates".to_string(),
                vec![doc! { "q": { "_id": 1i32 }, "u": { "$set": { "x": 1i32 } } }],
            )],
        )
        .await;
    ok(&update);
    assert_eq!(concern_of(&update).get_str("provenance").unwrap(), "clientSupplied");

    let delete = conn
        .command_with_sequences(
            "demo",
            doc! { "delete": "wc" },
            vec![("deletes".to_string(), vec![doc! { "q": { "_id": 6i32 }, "limit": 1i32 }])],
        )
        .await;
    ok(&delete);
    assert_eq!(concern_of(&delete).get_str("provenance").unwrap(), "customDefault");

    let bulk = conn
        .command_with_sequences(
            "demo",
            doc! { "bulkWrite": "wc", "writeConcern": { "w": 1i32 } },
            vec![(
                "ops".to_string(),
                vec![doc! { "insertOne": { "document": { "_id": 7i32 } } }],
            )],
        )
        .await;
    ok(&bulk);
    assert_eq!(concern_of(&bulk).get_i32("w").unwrap(), 1);
}

/// MDB-CON-002 / FR-MDB-042: `j: true` succeeds only after the durable hook
/// returns; a memory-mode container has no durability ack.
#[tokio::test]
async fn journaled() {
    let (lab, mut conn) = authenticated_lab().await;

    let puts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let deletes: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    {
        let recorded = Arc::clone(&puts);
        let removed = Arc::clone(&deletes);
        let mut cat = lab.catalog.write().unwrap();
        cat.set_durable_hooks(
            Some(Arc::new(move |_id, _mode, key, _bytes| {
                recorded.lock().unwrap().push(key.to_string());
                Ok(())
            })),
            None,
        );
        cat.set_durable_delete_hook(Some(Arc::new(move |_id, key| {
            removed.lock().unwrap().push(key.to_string());
            Ok(())
        })));
    }

    let inserted = insert(
        &mut conn,
        "journal",
        vec![doc! { "_id": "durable", "a": 1i32 }],
        doc! { "writeConcern": { "w": 1i32, "j": true } },
    )
    .await;
    ok(&inserted);
    assert_eq!(puts.lock().unwrap().as_slice(), ["durable".to_string()]);

    let deleted = conn
        .command_with_sequences(
            "demo",
            doc! { "delete": "journal", "writeConcern": { "w": 1i32, "j": true } },
            vec![("deletes".to_string(), vec![doc! { "q": { "_id": "durable" }, "limit": 1i32 }])],
        )
        .await;
    ok(&deleted);
    assert_eq!(deletes.lock().unwrap().as_slice(), ["durable".to_string()]);

    // Memory mode: no durability ack exists, refuse before the write.
    {
        let mut cat = lab.catalog.write().unwrap();
        cat.create(
            "demo",
            "mem",
            spacestorage_types::L3Model::DocumentStore,
            false,
            None,
            StorageModeChoice::Memory,
        )
        .expect("seed memory container");
    }
    let refused = insert(
        &mut conn,
        "mem",
        vec![doc! { "_id": 1i32 }],
        doc! { "writeConcern": { "w": 1i32, "j": true } },
    )
    .await;
    assert_eq!(refused.get_f64("ok").unwrap_or(0.0), 0.0);
    assert_eq!(code(&refused), 100, "{refused:?}");
    assert_eq!(errmsg(&refused), "quorum_unsatisfiable:j");
    assert!(puts.lock().unwrap().iter().all(|key| key != "mdb1:0a00000000000000"));
}

/// MDB-CON-003 / FR-MDB-043/044: `local` and `majority` map to the read
/// quorum; other levels are refused by name before the scan.
#[tokio::test]
async fn read_concern() {
    let (_lab, mut conn) = authenticated_lab().await;
    insert(&mut conn, "rc", vec![doc! { "_id": 1i32 }], doc! {}).await;

    for level in ["local", "majority"] {
        let reply = conn
            .command(
                "demo",
                doc! {
                    "find": "rc",
                    "filter": {},
                    "readConcern": { "level": level },
                },
            )
            .await;
        ok(&reply);
        assert_eq!(first_batch(&reply).len(), 1, "{level}: {reply:?}");
    }

    for level in ["linearizable", "snapshot", "available"] {
        let reply = conn
            .command(
                "demo",
                doc! {
                    "find": "rc",
                    "filter": {},
                    "readConcern": { "level": level },
                },
            )
            .await;
        assert_eq!(reply.get_f64("ok").unwrap_or(0.0), 0.0, "{level}: {reply:?}");
        assert_eq!(code(&reply), 115, "{level}: {reply:?}");
        assert_eq!(errmsg(&reply), format!("not_supported:{level}"));

        let aggregate = conn
            .command(
                "demo",
                doc! {
                    "aggregate": "rc",
                    "pipeline": [],
                    "cursor": {},
                    "readConcern": { "level": level },
                },
            )
            .await;
        assert_eq!(
            aggregate.get_f64("ok").unwrap_or(0.0),
            0.0,
            "{level}: {aggregate:?}"
        );
    }

    // The document is untouched by the refused reads.
    let all = conn.find_all("demo", "rc").await;
    assert_eq!(first_batch(&all).len(), 1);
}
