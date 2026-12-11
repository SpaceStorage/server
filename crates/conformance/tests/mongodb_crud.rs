//! MongoDB conformance (`026`) — CRUD surface (US2: T039–T044a).
//!
//! Every case drives the real `MongoDbHandler` over OP_MSG with an
//! authenticated SCRAM session; assertions read the reply documents and the
//! shared catalog through a second wire request, not handler internals.

mod support;

use spacestorage_handler_mongodb::bson::{Bson, Document, doc};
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

/// `_id`s of a `find` reply, sorted so catalog order never matters.
fn ids(reply: &Document) -> Vec<i32> {
    let mut ids: Vec<i32> = first_batch(reply)
        .iter()
        .map(|doc| doc.get_i32("_id").expect("int _id"))
        .collect();
    ids.sort_unstable();
    ids
}

fn write_errors(reply: &Document) -> Vec<Document> {
    reply
        .get_array("writeErrors")
        .map(|items| {
            items
                .iter()
                .map(|item| item.as_document().cloned().expect("write error document"))
                .collect()
        })
        .unwrap_or_default()
}

async fn ids_in(conn: &mut MongoConn, collection: &str, filter: Document) -> Vec<i32> {
    let reply = conn.command("demo", find_filter(collection, filter)).await;
    assert_eq!(reply.get_f64("ok").expect("ok"), 1.0, "{reply:?}");
    ids(&reply)
}

async fn insert_docs(conn: &mut MongoConn, collection: &str, docs: Vec<Document>) -> Document {
    conn.command_with_sequences(
        "demo",
        doc! { "insert": collection },
        vec![("documents".to_string(), docs)],
    )
    .await
}

async fn update_specs(conn: &mut MongoConn, collection: &str, specs: Vec<Document>) -> Document {
    conn.command_with_sequences(
        "demo",
        doc! { "update": collection },
        vec![("updates".to_string(), specs)],
    )
    .await
}

async fn delete_specs(conn: &mut MongoConn, collection: &str, specs: Vec<Document>) -> Document {
    conn.command_with_sequences(
        "demo",
        doc! { "delete": collection },
        vec![("deletes".to_string(), specs)],
    )
    .await
}

fn find_filter(collection: &str, filter: Document) -> Document {
    doc! { "find": collection, "filter": Bson::Document(filter) }
}

/// MDB-CRUD-001: insert → find by `_id` → update → delete on a new collection,
/// with BSON values (nested documents, arrays, dates, OIDs, binary, decimal)
/// unchanged by the round-trip.
#[tokio::test]
async fn id_round_trip() {
    let (_lab, mut conn) = authenticated_lab().await;
    let oid = Bson::ObjectId(spacestorage_handler_mongodb::bson::oid::ObjectId::new());
    let original = doc! {
        "_id": "k1",
        "name": "alpha",
        "nested": { "x": 1i32, "y": "two" },
        "arr": [1i32, 2i32, 3i32],
        "when": Bson::DateTime(spacestorage_handler_mongodb::bson::DateTime::from_millis(1_700_000_000_000)),
        "oid": oid.clone(),
        "payload": Bson::Binary(spacestorage_handler_mongodb::bson::Binary {
            subtype: spacestorage_handler_mongodb::bson::spec::BinarySubtype::Generic,
            bytes: vec![0, 1, 2, 255],
        }),
        "dec": Bson::Decimal128("1.250".parse().expect("decimal")),
    };
    let inserted = insert_docs(&mut conn, "roundtrip", vec![original.clone()]).await;
    assert_eq!(inserted.get_f64("ok").expect("ok"), 1.0, "{inserted:?}");
    assert_eq!(inserted.get_i32("n").expect("n"), 1);
    assert_eq!(
        inserted.get_array("insertedIds").expect("insertedIds")[0],
        Bson::String("k1".into())
    );

    let found = conn
        .command("demo", find_filter("roundtrip", doc! {"_id": "k1"}))
        .await;
    let batch = first_batch(&found);
    assert_eq!(batch.len(), 1, "{found:?}");
    assert_eq!(batch[0], original, "BSON bytes round-trip unchanged");

    let updated = update_specs(
        &mut conn,
        "roundtrip",
        vec![doc! {"q": {"_id": "k1"}, "u": {"$set": {"name": "beta"}}}],
    )
    .await;
    assert_eq!(updated.get_i32("n").expect("n"), 1, "{updated:?}");
    assert_eq!(updated.get_i32("nModified").expect("nModified"), 1);

    let found = conn
        .command("demo", find_filter("roundtrip", doc! {"_id": "k1"}))
        .await;
    assert_eq!(first_batch(&found)[0].get_str("name").expect("name"), "beta");

    let deleted = delete_specs(
        &mut conn,
        "roundtrip",
        vec![doc! {"q": {"_id": "k1"}, "limit": 1i32}],
    )
    .await;
    assert_eq!(deleted.get_i32("n").expect("n"), 1, "{deleted:?}");

    let found = conn.find_all("demo", "roundtrip").await;
    assert!(first_batch(&found).is_empty(), "{found:?}");

    // `delete` on a collection nothing ever created is zero affected and does
    // not create the container (FR-MDB-035).
    let deleted = delete_specs(
        &mut conn,
        "never_created",
        vec![doc! {"q": {"_id": 1i32}, "limit": 0i32}],
    )
    .await;
    assert_eq!(deleted.get_f64("ok").expect("ok"), 1.0, "{deleted:?}");
    assert_eq!(deleted.get_i32("n").expect("n"), 0);
}

/// MDB-CRUD-002 / FR-MDB-055: an omitted `_id` becomes a persisted ObjectId,
/// returned to the client.
#[tokio::test]
async fn generated_object_id() {
    let (_lab, mut conn) = authenticated_lab().await;
    let reply = insert_docs(&mut conn, "generated", vec![doc! {"name": "gen"}]).await;
    assert_eq!(reply.get_i32("n").expect("n"), 1, "{reply:?}");
    let returned = reply.get_array("insertedIds").expect("insertedIds")[0].clone();
    let Bson::ObjectId(returned_id) = returned else {
        panic!("insertedIds[0] must be an ObjectId, got {returned:?}");
    };

    let found = conn.find_all("demo", "generated").await;
    let batch = first_batch(&found);
    assert_eq!(batch.len(), 1, "{found:?}");
    let stored = batch[0].get("_id").expect("_id").clone();
    assert_eq!(stored, Bson::ObjectId(returned_id));
    assert!(
        matches!(stored, Bson::ObjectId(_)),
        "a generated _id stays an ObjectId, not a string"
    );
    assert_eq!(batch[0].get_str("name").expect("name"), "gen");

    // The generated key resolves through the `_id` fast path too.
    let found = conn
        .command(
            "demo",
            find_filter("generated", doc! {"_id": Bson::ObjectId(returned_id)}),
        )
        .await;
    assert_eq!(first_batch(&found).len(), 1);
}

/// MDB-CRUD-003 / FR-MDB-051/056: the closed find operator set on dotted
/// paths, and MongoDB BSON type ordering in comparisons.
#[tokio::test]
async fn filter_matrix() {
    let (_lab, mut conn) = authenticated_lab().await;
    let inserted = insert_docs(
        &mut conn,
        "filters",
        vec![
            doc! {"_id": 1i32, "n": 5i32, "s": "abc", "a": [1i32, 5i32, 9i32],
                  "o": {"x": 2i32, "y": "hi"}, "b": true,
                  "objs": [{"k": 1i32}, {"k": 5i32}]},
            doc! {"_id": 2i32, "n": 10i32, "s": "abd", "a": [2i32],
                  "o": {"x": 7i32}, "b": false},
            doc! {"_id": 3i32, "n": 15i32, "s": "zzz", "o": {"x": 3i32}},
        ],
    )
    .await;
    assert_eq!(inserted.get_i32("n").expect("n"), 3, "{inserted:?}");

    async fn ids_for(conn: &mut MongoConn, filter: Document) -> Vec<i32> {
        ids_in(conn, "filters", filter).await
    }

    // Comparison.
    assert_eq!(ids_for(&mut conn, doc! {"n": {"$gt": 5i32}}).await, vec![2, 3]);
    assert_eq!(
        ids_for(&mut conn, doc! {"n": {"$gte": 10i32, "$lt": 15i32}}).await,
        vec![2]
    );
    assert_eq!(ids_for(&mut conn, doc! {"n": {"$eq": 15i32}}).await, vec![3]);
    assert_eq!(ids_for(&mut conn, doc! {"n": {"$ne": 5i32}}).await, vec![2, 3]);
    // Membership.
    assert_eq!(ids_for(&mut conn, doc! {"n": {"$in": [5i32, 15i32]}}).await, vec![1, 3]);
    assert_eq!(ids_for(&mut conn, doc! {"n": {"$nin": [5i32, 15i32]}}).await, vec![2]);
    // Logical.
    assert_eq!(
        ids_for(&mut conn, doc! {"$or": [{"n": 5i32}, {"s": "zzz"}]}).await,
        vec![1, 3]
    );
    assert_eq!(
        ids_for(&mut conn, doc! {"$and": [{"n": {"$gt": 0i32}}, {"n": {"$lte": 10i32}}]}).await,
        vec![1, 2]
    );
    assert_eq!(
        ids_for(&mut conn, doc! {"$nor": [{"n": 5i32}, {"n": 10i32}]}).await,
        vec![3]
    );
    assert_eq!(
        ids_for(&mut conn, doc! {"n": {"$not": {"$gt": 5i32}}}).await,
        vec![1]
    );
    // Element.
    assert_eq!(ids_for(&mut conn, doc! {"b": {"$exists": true}}).await, vec![1, 2]);
    assert_eq!(
        ids_for(&mut conn, doc! {"b": {"$exists": false}}).await,
        vec![3]
    );
    assert_eq!(
        ids_for(&mut conn, doc! {"n": {"$type": "int"}}).await,
        vec![1, 2, 3]
    );
    assert_eq!(
        ids_for(&mut conn, doc! {"s": {"$type": "string"}}).await,
        vec![1, 2, 3]
    );
    // Array.
    assert_eq!(ids_for(&mut conn, doc! {"a": {"$size": 3i32}}).await, vec![1]);
    assert_eq!(
        ids_for(&mut conn, doc! {"objs": {"$elemMatch": {"k": {"$gt": 3i32}}}}).await,
        vec![1]
    );
    // Dotted paths.
    assert_eq!(ids_for(&mut conn, doc! {"o.x": {"$gt": 2i32}}).await, vec![2, 3]);
    assert_eq!(ids_for(&mut conn, doc! {"o.y": "hi"}).await, vec![1]);
    // Regex with flags.
    assert_eq!(
        ids_for(
            &mut conn,
            doc! {"s": {"$regex": "^AB", "$options": "i"}}
        )
        .await,
        vec![1, 2]
    );
    // Numeric comparison is cross-type (Int32 / Int64 / Double); ordering
    // across non-numeric brackets is a sort/`$min`/`$max` concern, while a
    // filter comparison only matches the field's own type bracket.
    insert_docs(
        &mut conn,
        "numeric",
        vec![
            doc! {"_id": 1i32, "n": 5i32},
            doc! {"_id": 2i32, "n": 5.5f64},
            doc! {"_id": 3i32, "n": 6i64},
        ],
    )
    .await;
    assert_eq!(
        ids_in(&mut conn, "numeric", doc! {"n": {"$gt": 5i32}}).await,
        vec![2, 3]
    );
    assert_eq!(
        ids_in(&mut conn, "numeric", doc! {"n": {"$lt": 6i64}}).await,
        vec![1, 2]
    );
    // A numeric field never matches a string comparison bound.
    assert_eq!(
        ids_in(&mut conn, "numeric", doc! {"n": {"$lt": "0"}}).await,
        Vec::<i32>::new()
    );
}

/// MDB-CRUD-004 / FR-MDB-053: replacement and every closed update operator,
/// plus `multi` and `upsert`.
#[tokio::test]
async fn update_matrix() {
    let (_lab, mut conn) = authenticated_lab().await;
    let inserted = insert_docs(
        &mut conn,
        "updates",
        vec![doc! {
            "_id": 1i32,
            "i": 1i32,
            "m": 2i32,
            "mn": 10i32,
            "mx": 10i32,
            "bson_min": 5i32,
            "bson_max": 5i32,
            "old": "x",
            "arr": [3i32],
            "nested": {"keep": true, "drop": "me"},
        }],
    )
    .await;
    assert_eq!(inserted.get_i32("n").expect("n"), 1, "{inserted:?}");

    let reply = update_specs(
        &mut conn,
        "updates",
        vec![doc! {
            "q": {"_id": 1i32},
            "u": {
                "$set": {"renamed": "set-me", "nested.keep": false},
                "$unset": {"old": "", "nested.drop": ""},
                "$inc": {"i": 2i32},
                "$mul": {"m": 3i32},
                "$min": {"mn": 4i32, "bson_min": "a"},
                "$max": {"mx": 12i32, "bson_max": "a"},
            },
        }],
    )
    .await;
    assert_eq!(reply.get_i32("n").expect("n"), 1, "{reply:?}");
    assert_eq!(reply.get_i32("nModified").expect("nModified"), 1);

    let doc = first_batch(&conn.command("demo", find_filter("updates", doc! {"_id": 1i32})).await)
        .remove(0);
    assert_eq!(doc.get_i32("i").expect("i"), 3);
    assert_eq!(doc.get_i32("m").expect("m"), 6);
    assert_eq!(doc.get_i32("mn").expect("mn"), 4);
    assert_eq!(doc.get_i32("mx").expect("mx"), 12);
    // BSON class ordering: a number sorts before a string, so `$min` keeps the
    // number and `$max` replaces it.
    assert_eq!(doc.get_i32("bson_min").expect("bson_min"), 5);
    assert_eq!(doc.get_str("bson_max").expect("bson_max"), "a");
    assert_eq!(doc.get_str("renamed").expect("renamed"), "set-me");
    assert!(!doc.contains_key("old"), "the unset path is gone: {doc:?}");
    let nested = doc.get_document("nested").expect("nested");
    assert!(!nested.get_bool("keep").expect("keep"));
    assert!(!nested.contains_key("drop"), "dotted $unset removed: {nested:?}");

    // `$rename`, `$push` with `$each`, `$addToSet` (dedup), `$pull`, `$pop`.
    let reply = update_specs(
        &mut conn,
        "updates",
        vec![doc! {
            "q": {"_id": 1i32},
            "u": {
                "$rename": {"renamed": "moved"},
                "$push": {"arr": {"$each": [4i32, 5i32]}},
                "$addToSet": {"arr": 3i32},
            },
        }],
    )
    .await;
    assert_eq!(reply.get_i32("nModified").expect("nModified"), 1, "{reply:?}");

    let reply = update_specs(
        &mut conn,
        "updates",
        vec![doc! {
            "q": {"_id": 1i32},
            "u": {"$pull": {"arr": {"$gt": 3i32}}, "$pop": {"arr": -1i32}},
        }],
    )
    .await;
    assert_eq!(reply.get_i32("nModified").expect("nModified"), 1, "{reply:?}");

    let doc = first_batch(&conn.command("demo", find_filter("updates", doc! {"_id": 1i32})).await)
        .remove(0);
    assert_eq!(doc.get_str("moved").expect("moved"), "set-me");
    assert!(!doc.contains_key("renamed"));
    // [3] → push 4,5 → addToSet 3 no-op → pull >3 drops 4,5 → pop -1 drops 3.
    assert_eq!(doc.get_array("arr").expect("arr"), &Vec::<Bson>::new());

    // Replacement keeps the stored `_id` and drops every other field.
    let reply = update_specs(
        &mut conn,
        "updates",
        vec![doc! {"q": {"_id": 1i32}, "u": {"only": "replacement"}}],
    )
    .await;
    assert_eq!(reply.get_i32("nModified").expect("nModified"), 1, "{reply:?}");
    let doc = first_batch(&conn.command("demo", find_filter("updates", doc! {"_id": 1i32})).await)
        .remove(0);
    assert_eq!(doc.get_i32("_id").expect("_id"), 1);
    assert_eq!(doc.get_str("only").expect("only"), "replacement");
    assert!(!doc.contains_key("i"), "replacement dropped the old fields: {doc:?}");

    // `multi: true` updates every match.
    insert_docs(
        &mut conn,
        "multi",
        vec![
            doc! {"_id": 1i32, "g": 1i32},
            doc! {"_id": 2i32, "g": 1i32},
            doc! {"_id": 3i32, "g": 2i32},
        ],
    )
    .await;
    let reply = update_specs(
        &mut conn,
        "multi",
        vec![doc! {"q": {"g": 1i32}, "u": {"$set": {"mark": true}}, "multi": true}],
    )
    .await;
    assert_eq!(reply.get_i32("n").expect("n"), 2, "{reply:?}");
    assert_eq!(reply.get_i32("nModified").expect("nModified"), 2);
    assert_eq!(ids(&conn.command("demo", find_filter("multi", doc! {"mark": true})).await), vec![1, 2]);

    // Inserting upsert: the filter equalities plus the operators become a new
    // document; the reply reports `n: 1`, `nModified: 0` and `upserted`.
    let reply = update_specs(
        &mut conn,
        "upserts",
        vec![doc! {"q": {"u": 7i32}, "u": {"$set": {"v": 2i32}}, "upsert": true}],
    )
    .await;
    assert_eq!(reply.get_f64("ok").expect("ok"), 1.0, "{reply:?}");
    assert_eq!(reply.get_i32("n").expect("n"), 1);
    assert_eq!(reply.get_i32("nModified").expect("nModified"), 0);
    let upserted = reply.get_array("upserted").expect("upserted");
    assert_eq!(upserted.len(), 1, "{reply:?}");
    let upserted_doc = first_batch(&conn.command("demo", find_filter("upserts", doc! {"u": 7i32})).await)
        .remove(0);
    assert_eq!(upserted_doc.get_i32("v").expect("v"), 2);
    assert_eq!(
        upserted[0].as_document().expect("upserted[0]").get("_id"),
        upserted_doc.get("_id"),
    );
}

/// MDB-CRUD-005 / FR-MDB-057: `ordered: true` stops at the first error and
/// keeps earlier successes; `ordered: false` continues and reports each error.
#[tokio::test]
async fn bulk_ordered_unordered() {
    let (_lab, mut conn) = authenticated_lab().await;
    insert_docs(&mut conn, "ordered", vec![doc! {"_id": 2i32, "v": "old"}]).await;

    let ordered = insert_docs(
        &mut conn,
        "ordered",
        vec![
            doc! {"_id": 1i32, "v": "one"},
            doc! {"_id": 2i32, "v": "duplicate"},
            doc! {"_id": 3i32, "v": "three"},
        ],
    )
    .await;
    assert_eq!(ordered.get_i32("n").expect("n"), 1, "{ordered:?}");
    let errors = write_errors(&ordered);
    assert_eq!(errors.len(), 1, "{ordered:?}");
    assert_eq!(errors[0].get_i32("index").expect("index"), 1);
    assert_eq!(errors[0].get_i32("code").expect("code"), 11000);
    // The earlier success is kept and the later document was not attempted.
    assert_eq!(ids(&conn.find_all("demo", "ordered").await), vec![1, 2]);
    let stored_two = first_batch(&conn.command("demo", find_filter("ordered", doc! {"_id": 2i32})).await)
        .remove(0);
    assert_eq!(stored_two.get_str("v").expect("v"), "old");

    let unordered = conn
        .command_with_sequences(
            "demo",
            doc! { "insert": "ordered", "ordered": false },
            vec![(
                "documents".to_string(),
                vec![
                    doc! {"_id": 4i32, "v": "four"},
                    doc! {"_id": 2i32, "v": "duplicate"},
                    doc! {"_id": 5i32, "v": "five"},
                ],
            )],
        )
        .await;
    assert_eq!(unordered.get_i32("n").expect("n"), 2, "{unordered:?}");
    let errors = write_errors(&unordered);
    assert_eq!(errors.len(), 1, "{unordered:?}");
    assert_eq!(errors[0].get_i32("index").expect("index"), 1);
    assert_eq!(errors[0].get_i32("code").expect("code"), 11000);
    // Earlier successes stay; the failure did not roll them back, and the run
    // continued past the error.
    assert_eq!(ids(&conn.find_all("demo", "ordered").await), vec![1, 2, 4, 5]);
}

/// FR-MDB-054: an unlisted filter or update operator refuses the whole request
/// by name (40324) and leaves the document unchanged. MDB-CRUD-006 /
/// FR-MDB-095: `fs.files` and `fs.chunks` are ordinary collections.
#[tokio::test]
async fn unsupported_operator_refused_and_fs_collections_ordinary() {
    let (_lab, mut conn) = authenticated_lab().await;
    insert_docs(&mut conn, "refuse", vec![doc! {"_id": "r1", "v": 1i32}]).await;

    let refuse = conn
        .command(
            "demo",
            find_filter("refuse", doc! {"$expr": {"$eq": ["$v", 1i32]}}),
        )
        .await;
    assert_eq!(refuse.get_f64("ok").expect("ok"), 0.0, "{refuse:?}");
    assert_eq!(refuse.get_i32("code").expect("code"), 40324);
    assert!(refuse.get_str("errmsg").expect("errmsg").contains("$expr"));

    for operator in ["$currentDate", "$setOnInsert", "$bit"] {
        let update = doc! { (operator): {"v": 2i32} };
        let reply = update_specs(
            &mut conn,
            "refuse",
            vec![doc! {"q": {"_id": "r1"}, "u": update}],
        )
        .await;
        let errors = write_errors(&reply);
        assert_eq!(errors.len(), 1, "{operator}: {reply:?}");
        assert_eq!(errors[0].get_i32("code").expect("code"), 40324, "{operator}");
        assert!(
            errors[0].get_str("errmsg").expect("errmsg").contains(operator),
            "{operator}: {reply:?}"
        );
    }
    // A refused `$push` modifier names the modifier.
    let reply = update_specs(
        &mut conn,
        "refuse",
        vec![doc! {"q": {"_id": "r1"}, "u": {"$push": {"a": {"$slice": 1i32}}}}],
    )
    .await;
    let errors = write_errors(&reply);
    assert_eq!(errors.len(), 1, "{reply:?}");
    assert!(errors[0].get_str("errmsg").expect("errmsg").contains("$slice"));
    // Nothing above mutated the stored document.
    let doc = first_batch(&conn.command("demo", find_filter("refuse", doc! {"_id": "r1"})).await)
        .remove(0);
    assert_eq!(doc, doc! {"_id": "r1", "v": 1i32}, "{doc:?}");

    // GridFS collections are ordinary: no command set, plain CRUD.
    let files = insert_docs(
        &mut conn,
        "fs.files",
        vec![doc! {"_id": "f1", "filename": "a.bin", "length": 4i32}],
    )
    .await;
    assert_eq!(files.get_i32("n").expect("n"), 1, "{files:?}");
    let chunks = insert_docs(
        &mut conn,
        "fs.chunks",
        vec![doc! {
            "_id": "c1",
            "files_id": "f1",
            "n": 0i32,
            "data": Bson::Binary(spacestorage_handler_mongodb::bson::Binary {
                subtype: spacestorage_handler_mongodb::bson::spec::BinarySubtype::Generic,
                bytes: vec![9, 9, 9, 9],
            }),
        }],
    )
    .await;
    assert_eq!(chunks.get_i32("n").expect("n"), 1, "{chunks:?}");

    let found = first_batch(&conn.command("demo", find_filter("fs.files", doc! {"_id": "f1"})).await);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].get_str("filename").expect("filename"), "a.bin");
    let found = first_batch(&conn.command("demo", find_filter("fs.chunks", doc! {"files_id": "f1"})).await);
    assert_eq!(found.len(), 1);
    let data = found[0].get("data").expect("data");
    assert_eq!(
        data,
        &Bson::Binary(spacestorage_handler_mongodb::bson::Binary {
            subtype: spacestorage_handler_mongodb::bson::spec::BinarySubtype::Generic,
            bytes: vec![9, 9, 9, 9],
        })
    );

    let updated = update_specs(
        &mut conn,
        "fs.files",
        vec![doc! {"q": {"_id": "f1"}, "u": {"$set": {"length": 8i32}}}],
    )
    .await;
    assert_eq!(updated.get_i32("nModified").expect("nModified"), 1, "{updated:?}");
    let deleted = delete_specs(
        &mut conn,
        "fs.chunks",
        vec![doc! {"q": {"files_id": "f1"}, "limit": 0i32}],
    )
    .await;
    assert_eq!(deleted.get_i32("n").expect("n"), 1, "{deleted:?}");

    // There is no GridFS command set: `filemd5` is a named refusal.
    let filemd5 = conn
        .command("demo", doc! {"filemd5": "f1", "root": "fs"})
        .await;
    assert_eq!(filemd5.get_f64("ok").expect("ok"), 0.0, "{filemd5:?}");
    assert_eq!(filemd5.get_i32("code").expect("code"), 115);
    assert!(filemd5.get_str("errmsg").expect("errmsg").contains("filemd5"));
}

/// MDB-CRUD-007 / FR-MDB-055/101: the implicit `_id_` index applies to
/// `insert`, `bulkWrite` `insertOne`, and an inserting `upsert`; the stored
/// document is never overwritten.
#[tokio::test]
async fn implicit_id_unique() {
    let (_lab, mut conn) = authenticated_lab().await;
    insert_docs(&mut conn, "unique", vec![doc! {"_id": "dup", "v": 1i32}]).await;

    let duplicate = insert_docs(&mut conn, "unique", vec![doc! {"_id": "dup", "v": 2i32}]).await;
    assert_eq!(duplicate.get_i32("n").expect("n"), 0, "{duplicate:?}");
    let errors = write_errors(&duplicate);
    assert_eq!(errors.len(), 1, "{duplicate:?}");
    assert_eq!(errors[0].get_i32("code").expect("code"), 11000);
    assert!(errors[0].get_str("errmsg").expect("errmsg").contains("_id_"));
    assert_eq!(
        errors[0]
            .get_document("keyValue")
            .expect("keyValue")
            .get_str("_id")
            .expect("keyValue._id"),
        "dup"
    );

    let bulk = conn
        .command_with_sequences(
            "demo",
            doc! { "bulkWrite": "unique" },
            vec![(
                "ops".to_string(),
                vec![doc! {"insertOne": {"document": {"_id": "dup", "v": 3i32}}}],
            )],
        )
        .await;
    let errors = write_errors(&bulk);
    assert_eq!(errors.len(), 1, "{bulk:?}");
    assert_eq!(errors[0].get_i32("code").expect("code"), 11000);
    assert!(errors[0].get_str("errmsg").expect("errmsg").contains("_id_"));

    // An inserting upsert computes `_id: "dup"` from its equality filter, hits
    // the same guard, and writes nothing.
    let reply = update_specs(
        &mut conn,
        "unique",
        vec![doc! {
            "q": {"_id": "dup", "tag": "missing"},
            "u": {"$set": {"v": 9i32}},
            "upsert": true,
        }],
    )
    .await;
    let errors = write_errors(&reply);
    assert_eq!(errors.len(), 1, "{reply:?}");
    assert_eq!(errors[0].get_i32("code").expect("code"), 11000);
    let kv = errors[0].get_document("keyValue").expect("keyValue");
    assert_eq!(kv.get_str("_id").expect("keyValue._id"), "dup");

    // Exactly one row, still the first version.
    let found = first_batch(&conn.command("demo", find_filter("unique", doc! {"_id": "dup"})).await);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].get_i32("v").expect("v"), 1);
}
