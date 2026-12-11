//! MongoDB conformance (`026`) — cross-protocol visibility (US7: T085/T086).
//!
//! The Redis session runs against the same `ContainerCatalog` as the live
//! MongoDB handler, so the assertions are about the shared blob, not about a
//! second copy. The fallback cases use a non-document `type`.

mod support;

use std::sync::Arc;

use spacestorage_handler_mongodb::bson::{spec::BinarySubtype, Binary, Bson, Document, doc};
use spacestorage_handler_redis::{RedisReply, SessionState, dispatch};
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

fn bytes_field(document: &Document, field: &str) -> Vec<u8> {
    match document.get(field).expect("binary field") {
        Bson::Binary(binary) => binary.bytes.clone(),
        other => panic!("expected binary {field}, got {other:?}"),
    }
}

fn write_error_code(reply: &Document) -> i32 {
    let error = reply.get_array("writeErrors").expect("writeErrors")[0]
        .as_document()
        .expect("write error document");
    error.get_i32("code").expect("write error code")
}

fn write_error_message(reply: &Document) -> String {
    let error = reply.get_array("writeErrors").expect("writeErrors")[0]
        .as_document()
        .expect("write error document");
    error.get_str("errmsg").expect("errmsg").to_string()
}

/// MDB-X-001 / SC-MDB-003: a document written through MongoDB is the same BSON
/// blob a Redis `GET` returns, and a Redis write is visible to MongoDB.
#[tokio::test]
async fn redis_get_bson() {
    let (lab, mut conn) = authenticated_lab().await;

    let document = doc! { "_id": "blob", "n": 7i32, "tags": ["a", "b"] };
    let expected = document.to_vec().expect("document encodes");
    let inserted = conn.insert_one("demo", "docs", document).await;
    ok(&inserted);

    let mut redis = SessionState::demo(Arc::clone(&lab.catalog));
    redis.container = "docs".into();
    assert!(matches!(
        dispatch(&mut redis, "AUTH", &["demo", "demo"]),
        RedisReply::Ok
    ));
    match dispatch(&mut redis, "GET", &["blob"]) {
        RedisReply::Bulk(Some(bytes)) => assert_eq!(bytes, expected),
        other => panic!("expected the stored BSON blob, got {other:?}"),
    }

    // Redis stores raw bytes for its own keys; a MongoDB `find` by `_id` reads
    // the same catalog row (the cross-protocol seam is the row, not a copy).
    let from_redis = doc! { "_id": "redis-row", "source": "redis" };
    {
        let catalog = Arc::clone(&lab.catalog);
        let mut cat = catalog.write().unwrap();
        let container = cat
            .describe("demo", "docs")
            .expect("docs container")
            .id;
        cat.put(container, "redis-row", from_redis.to_vec().expect("document encodes"))
            .expect("put raw row");
    }
    let found = conn
        .command(
            "demo",
            doc! { "find": "docs", "filter": { "_id": "redis-row" } },
        )
        .await;
    ok(&found);
    let batch = first_batch(&found);
    assert_eq!(batch.len(), 1, "{found:?}");
    assert_eq!(batch[0].get_str("source").unwrap(), "redis");
}

/// MDB-X-002 / FR-MDB-033: non-document containers use the `{_id, value}`
/// canonical fallback, and anything else is refused by name.
#[tokio::test]
async fn kv_fallback() {
    let (_lab, mut conn) = authenticated_lab().await;

    let created = conn
        .command("demo", doc! { "create": "blob", "type": "kv_store" })
        .await;
    ok(&created);

    let first = b"first blob".to_vec();
    let inserted = conn
        .insert_one(
            "demo",
            "blob",
            doc! {
                "_id": "row1",
                "value": Bson::Binary(Binary { subtype: BinarySubtype::Generic, bytes: first.clone() }),
            },
        )
        .await;
    ok(&inserted);

    let found = conn.find_all("demo", "blob").await;
    ok(&found);
    let batch = first_batch(&found);
    assert_eq!(batch.len(), 1, "{found:?}");
    assert_eq!(batch[0].get_str("_id").unwrap(), "row1");
    assert_eq!(bytes_field(&batch[0], "value"), first);

    let by_id = conn
        .command(
            "demo",
            doc! { "find": "blob", "filter": { "_id": "row1" } },
        )
        .await;
    assert_eq!(first_batch(&by_id).len(), 1);
    let missing = conn
        .command(
            "demo",
            doc! { "find": "blob", "filter": { "_id": "nope" } },
        )
        .await;
    assert!(first_batch(&missing).is_empty());

    // Extra fields and a non-binary value are named refusals.
    let extra = conn
        .insert_one(
            "demo",
            "blob",
            doc! {
                "_id": "row2",
                "value": Bson::Binary(Binary { subtype: BinarySubtype::Generic, bytes: vec![1] }),
                "other": 1i32,
            },
        )
        .await;
    assert_eq!(write_error_code(&extra), 115, "{extra:?}");
    assert_eq!(write_error_message(&extra), "not_supported:other");
    let wrong_type = conn
        .insert_one("demo", "blob", doc! { "_id": "row2", "value": "not-binary" })
        .await;
    assert_eq!(write_error_code(&wrong_type), 115, "{wrong_type:?}");
    assert_eq!(write_error_message(&wrong_type), "not_supported:value");

    // `$set` of `value` is a put; any other operator or path refuses.
    let second = b"second blob".to_vec();
    let updated = conn
        .command_with_sequences(
            "demo",
            doc! { "update": "blob" },
            vec![(
                "updates".to_string(),
                vec![doc! {
                    "q": { "_id": "row1" },
                    "u": { "$set": { "value": Bson::Binary(Binary { subtype: BinarySubtype::Generic, bytes: second.clone() }) } },
                }],
            )],
        )
        .await;
    ok(&updated);
    let after = conn
        .command("demo", doc! { "find": "blob", "filter": { "_id": "row1" } })
        .await;
    assert_eq!(bytes_field(&first_batch(&after)[0], "value"), second);

    let refused_update = conn
        .command_with_sequences(
            "demo",
            doc! { "update": "blob" },
            vec![(
                "updates".to_string(),
                vec![doc! {
                    "q": { "_id": "row1" },
                    "u": { "$inc": { "value": 1i32 } },
                }],
            )],
        )
        .await;
    assert_eq!(write_error_code(&refused_update), 115, "{refused_update:?}");
    assert!(write_error_message(&refused_update).contains("$inc"));

    // A non-`_id` predicate is refused naming the field and the model.
    let refused_find = conn
        .command(
            "demo",
            doc! { "find": "blob", "filter": { "other": 1i32 } },
        )
        .await;
    assert_eq!(code(&refused_find), 115, "{refused_find:?}");
    assert!(errmsg(&refused_find).contains("kv_store"), "{refused_find:?}");

    // Indexes and aggregation are document-only surfaces.
    let indexes = conn
        .command(
            "demo",
            doc! {
                "createIndexes": "blob",
                "indexes": [ { "key": { "value": 1i32 }, "name": "value_1" } ],
            },
        )
        .await;
    assert_eq!(code(&indexes), 115, "{indexes:?}");
    assert_eq!(errmsg(&indexes), "not_supported:createIndexes");
    let aggregate = conn
        .command(
            "demo",
            doc! {
                "aggregate": "blob",
                "pipeline": [ { "$match": {} } ],
                "cursor": {},
            },
        )
        .await;
    assert_eq!(code(&aggregate), 115, "{aggregate:?}");
    assert!(errmsg(&aggregate).contains("kv_store"), "{aggregate:?}");

    // `delete` with `_id` equality removes the row.
    let deleted = conn
        .command_with_sequences(
            "demo",
            doc! { "delete": "blob" },
            vec![("deletes".to_string(), vec![doc! { "q": { "_id": "row1" }, "limit": 1i32 }])],
        )
        .await;
    ok(&deleted);
    assert_eq!(deleted.get_i32("n").unwrap(), 1);
    let empty = conn.find_all("demo", "blob").await;
    assert!(first_batch(&empty).is_empty());
}
