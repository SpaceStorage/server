//! MongoDB conformance (`026`) — closed aggregation pipeline (US5: T070–T071).
//!
//! Every case drives the real `MongoDbHandler` over OP_MSG with an
//! authenticated SCRAM session; expectations are hand-computed over the
//! fixture below, not read back from the plan.

mod support;

use std::sync::Arc;

use spacestorage_compat::{LimitServices, Limits, SessionCounters};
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

fn next_batch(reply: &Document) -> Vec<Document> {
    reply
        .get_document("cursor")
        .expect("cursor reply")
        .get_array("nextBatch")
        .expect("nextBatch")
        .iter()
        .map(|value| value.as_document().cloned().expect("document batch item"))
        .collect()
}

fn cursor_id(reply: &Document) -> i64 {
    reply
        .get_document("cursor")
        .expect("cursor reply")
        .get_i64("id")
        .expect("cursor id")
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

fn int_field(document: &Document, field: &str) -> i64 {
    match document.get(field).unwrap_or_else(|| panic!("{field} missing")) {
        Bson::Int32(value) => *value as i64,
        Bson::Int64(value) => *value,
        other => panic!("expected an integer {field}, got {other:?}"),
    }
}

/// Accumulator arithmetic is fixed; the BSON width of a numeric result is not
/// pinned by the contract, so compare numerically.
fn number_field(document: &Document, field: &str) -> f64 {
    match document.get(field).unwrap_or_else(|| panic!("{field} missing")) {
        Bson::Int32(value) => *value as f64,
        Bson::Int64(value) => *value as f64,
        Bson::Double(value) => *value,
        other => panic!("expected a number {field}, got {other:?}"),
    }
}

async fn insert_docs(conn: &mut MongoConn, collection: &str, docs: Vec<Document>) -> Document {
    conn.command_with_sequences(
        "demo",
        doc! { "insert": collection },
        vec![("documents".to_string(), docs)],
    )
    .await
}

fn find_filter(collection: &str, filter: Document) -> Document {
    doc! { "find": collection, "filter": Bson::Document(filter) }
}

async fn ids(conn: &mut MongoConn, collection: &str) -> Vec<i32> {
    let reply = conn.find_all("demo", collection).await;
    let mut ids: Vec<i32> = first_batch(&reply)
        .iter()
        .map(|doc| doc.get_i32("_id").expect("int _id"))
        .collect();
    ids.sort_unstable();
    ids
}

async fn aggregate(
    conn: &mut MongoConn,
    collection: &str,
    pipeline: Vec<Document>,
    batch_size: Option<i32>,
) -> Document {
    let mut cursor = Document::new();
    if let Some(size) = batch_size {
        cursor.insert("batchSize", Bson::Int32(size));
    }
    conn.command(
        "demo",
        doc! {
            "aggregate": collection,
            "pipeline": Bson::Array(pipeline.into_iter().map(Bson::Document).collect()),
            "cursor": Bson::Document(cursor),
        },
    )
    .await
}

/// The shared fixture: three orders and two lookup targets in `demo`.
async fn seed(conn: &mut MongoConn) {
    let orders = insert_docs(
        conn,
        "orders",
        vec![
            doc! {"_id": 1i32, "cat": "a", "amount": 10i32, "tags": ["x", "y"], "item": "i1"},
            doc! {"_id": 2i32, "cat": "a", "amount": 20i32, "tags": ["x"], "item": "i2"},
            doc! {"_id": 3i32, "cat": "b", "amount": 30i32, "tags": [], "item": "i3"},
        ],
    )
    .await;
    assert_eq!(orders.get_i32("n").expect("n"), 3, "{orders:?}");
    let items = insert_docs(
        conn,
        "items",
        vec![
            doc! {"_id": "i1", "sku": "i1", "name": "one"},
            doc! {"_id": "i2", "sku": "i2", "name": "two"},
        ],
    )
    .await;
    assert_eq!(items.get_i32("n").expect("n"), 2, "{items:?}");
}

/// MDB-AGG-001 / FR-MDB-070/071: every allowed stage produces the
/// hand-computed result, and an aggregate cursor walks with `getMore`.
#[tokio::test]
async fn pipeline_fixtures() {
    let (_lab, mut conn) = authenticated_lab().await;
    seed(&mut conn).await;

    // `$match` + `$sort` + `$project` (inclusion, `_id` dropped).
    let reply = aggregate(
        &mut conn,
        "orders",
        vec![
            doc! {"$match": {"cat": "a"}},
            doc! {"$sort": {"amount": -1i32}},
            doc! {"$project": {"item": 1i32, "_id": 0i32}},
        ],
        None,
    )
    .await;
    assert_eq!(reply.get_f64("ok").expect("ok"), 1.0, "{reply:?}");
    let batch = first_batch(&reply);
    assert_eq!(batch.len(), 2, "{reply:?}");
    assert_eq!(batch[0], doc! {"item": "i2"});
    assert_eq!(batch[1], doc! {"item": "i1"});

    // `$skip` + `$limit`.
    let reply = aggregate(
        &mut conn,
        "orders",
        vec![
            doc! {"$sort": {"_id": 1i32}},
            doc! {"$skip": 1i64},
            doc! {"$limit": 1i64},
        ],
        None,
    )
    .await;
    let batch = first_batch(&reply);
    assert_eq!(batch.len(), 1, "{reply:?}");
    assert_eq!(batch[0].get_i32("_id").expect("_id"), 2);

    // `$addFields` keeps the input row and adds computed fields.
    let reply = aggregate(
        &mut conn,
        "orders",
        vec![
            doc! {"$match": {"_id": 1i32}},
            doc! {"$addFields": {
                "copy": "$amount",
                "is_a": {"$eq": ["$cat", "a"]},
            }},
        ],
        None,
    )
    .await;
    let batch = first_batch(&reply);
    assert_eq!(batch.len(), 1, "{reply:?}");
    assert_eq!(batch[0].get_i32("amount").expect("amount"), 10);
    assert_eq!(int_field(&batch[0], "copy"), 10);
    assert_eq!(batch[0].get_bool("is_a").expect("is_a"), true);

    // `$unset` drops exactly the named field.
    let reply = aggregate(
        &mut conn,
        "orders",
        vec![
            doc! {"$match": {"_id": 1i32}},
            doc! {"$unset": "tags"},
        ],
        None,
    )
    .await;
    let batch = first_batch(&reply);
    assert_eq!(batch.len(), 1, "{reply:?}");
    assert!(!batch[0].contains_key("tags"), "{batch:?}");
    assert_eq!(batch[0].get_str("cat").expect("cat"), "a");
    assert_eq!(batch[0].get_i32("amount").expect("amount"), 10);

    // `$group` with every allowed accumulator.
    let reply = aggregate(
        &mut conn,
        "orders",
        vec![
            doc! {"$group": {
                "_id": "$cat",
                "total": {"$sum": "$amount"},
                "avg": {"$avg": "$amount"},
                "min": {"$min": "$amount"},
                "max": {"$max": "$amount"},
                "first": {"$first": "$item"},
                "last": {"$last": "$item"},
                "all": {"$push": "$item"},
                "uniq": {"$addToSet": "$cat"},
            }},
            doc! {"$sort": {"_id": 1i32}},
        ],
        None,
    )
    .await;
    let batch = first_batch(&reply);
    assert_eq!(batch.len(), 2, "{reply:?}");
    let a = &batch[0];
    assert_eq!(a.get_str("_id").expect("_id"), "a");
    assert_eq!(number_field(a, "total"), 30.0);
    assert_eq!(number_field(a, "avg"), 15.0);
    assert_eq!(int_field(a, "min"), 10);
    assert_eq!(int_field(a, "max"), 20);
    assert_eq!(a.get_str("first").expect("first"), "i1");
    assert_eq!(a.get_str("last").expect("last"), "i2");
    assert_eq!(
        a.get_array("all").expect("all"),
        &vec![Bson::String("i1".into()), Bson::String("i2".into())]
    );
    assert_eq!(
        a.get_array("uniq").expect("uniq"),
        &vec![Bson::String("a".into())]
    );
    let b = &batch[1];
    assert_eq!(b.get_str("_id").expect("_id"), "b");
    assert_eq!(number_field(b, "total"), 30.0);
    assert_eq!(b.get_str("first").expect("first"), "i3");
    assert_eq!(
        b.get_array("all").expect("all"),
        &vec![Bson::String("i3".into())]
    );

    // `$group` with `_id: null` and the `$sum: 1` row counter.
    let reply = aggregate(
        &mut conn,
        "orders",
        vec![doc! {"$group": {"_id": null, "n": {"$sum": 1i32}}}],
        None,
    )
    .await;
    let batch = first_batch(&reply);
    assert_eq!(batch.len(), 1, "{reply:?}");
    assert!(batch[0].get("_id").map(|v| v == &Bson::Null).unwrap_or(false));
    assert_eq!(int_field(&batch[0], "n"), 3);

    // `$unwind` splits arrays and drops empty/missing ones.
    let reply = aggregate(
        &mut conn,
        "orders",
        vec![
            doc! {"$match": {"_id": 1i32}},
            doc! {"$unwind": "$tags"},
            doc! {"$sort": {"tags": 1i32}},
            doc! {"$project": {"tags": 1i32, "_id": 0i32}},
        ],
        None,
    )
    .await;
    let batch = first_batch(&reply);
    assert_eq!(batch.len(), 2, "{reply:?}");
    assert_eq!(batch[0], doc! {"tags": "x"});
    assert_eq!(batch[1], doc! {"tags": "y"});

    let reply = aggregate(
        &mut conn,
        "orders",
        vec![
            doc! {"$unwind": "$tags"},
            doc! {"$group": {"_id": null, "n": {"$sum": 1i32}}},
        ],
        None,
    )
    .await;
    let batch = first_batch(&reply);
    assert_eq!(int_field(&batch[0], "n"), 3, "the empty array is dropped: {reply:?}");

    // `$lookup` keeps matches in the `as` array.
    let reply = aggregate(
        &mut conn,
        "orders",
        vec![
            doc! {"$match": {"_id": 1i32}},
            doc! {"$lookup": {
                "from": "items",
                "localField": "item",
                "foreignField": "sku",
                "as": "joined",
            }},
        ],
        None,
    )
    .await;
    let batch = first_batch(&reply);
    assert_eq!(batch.len(), 1, "{reply:?}");
    let joined = batch[0].get_array("joined").expect("joined");
    assert_eq!(joined.len(), 1, "{reply:?}");
    let joined = joined[0].as_document().expect("joined document");
    assert_eq!(joined.get_str("sku").expect("sku"), "i1");
    assert_eq!(joined.get_str("name").expect("name"), "one");
    // The left document is preserved.
    assert_eq!(batch[0].get_str("cat").expect("cat"), "a");

    // `$lookup` + `$unwind` is an inner join: the unmatched order disappears.
    let reply = aggregate(
        &mut conn,
        "orders",
        vec![
            doc! {"$lookup": {
                "from": "items",
                "localField": "item",
                "foreignField": "sku",
                "as": "joined",
            }},
            doc! {"$unwind": "$joined"},
            doc! {"$project": {"_id": 1i32, "name": "$joined.name"}},
            doc! {"$sort": {"_id": 1i32}},
        ],
        None,
    )
    .await;
    let batch = first_batch(&reply);
    assert_eq!(batch.len(), 2, "{reply:?}");
    assert_eq!(batch[0].get_i32("_id").expect("_id"), 1);
    assert_eq!(batch[0].get_str("name").expect("name"), "one");
    assert_eq!(batch[1].get_i32("_id").expect("_id"), 2);
    assert_eq!(batch[1].get_str("name").expect("name"), "two");

    // `$count`.
    let reply = aggregate(
        &mut conn,
        "orders",
        vec![
            doc! {"$match": {"cat": "a"}},
            doc! {"$count": "total"},
        ],
        None,
    )
    .await;
    let batch = first_batch(&reply);
    assert_eq!(batch.len(), 1, "{reply:?}");
    assert_eq!(int_field(&batch[0], "total"), 2);

    // `$sortByCount`.
    let reply = aggregate(&mut conn, "orders", vec![doc! {"$sortByCount": "$cat"}], None).await;
    let batch = first_batch(&reply);
    assert_eq!(batch.len(), 2, "{reply:?}");
    assert_eq!(batch[0].get_str("_id").expect("_id"), "a");
    assert_eq!(int_field(&batch[0], "count"), 2);
    assert_eq!(batch[1].get_str("_id").expect("_id"), "b");
    assert_eq!(int_field(&batch[1], "count"), 1);

    // Empty pipeline returns every document; an empty match returns none.
    let reply = aggregate(&mut conn, "orders", Vec::new(), None).await;
    assert_eq!(first_batch(&reply).len(), 3, "{reply:?}");
    let reply = aggregate(
        &mut conn,
        "orders",
        vec![doc! {"$match": {"cat": "zzz"}}],
        None,
    )
    .await;
    assert_eq!(reply.get_f64("ok").expect("ok"), 1.0, "{reply:?}");
    assert!(first_batch(&reply).is_empty(), "{reply:?}");

    // Aggregate results are a cursor: `batchSize: 1` leaves a live id that
    // `getMore` drains (FR-MDB-058 / data-model §6).
    let reply = aggregate(
        &mut conn,
        "orders",
        vec![
            doc! {"$group": {"_id": "$cat"}},
            doc! {"$sort": {"_id": 1i32}},
        ],
        Some(1),
    )
    .await;
    assert_eq!(first_batch(&reply).len(), 1, "{reply:?}");
    let id = cursor_id(&reply);
    assert_ne!(id, 0, "an incomplete batch keeps a cursor: {reply:?}");
    let more = conn
        .command(
            "demo",
            doc! {"getMore": id, "collection": "orders", "batchSize": 1i32},
        )
        .await;
    assert_eq!(next_batch(&more).len(), 1, "{more:?}");
    assert_eq!(cursor_id(&more), 0, "the second batch exhausts the cursor");
    assert!(
        more.get_document("cursor")
            .expect("cursor")
            .get_array("nextBatch")
            .expect("nextBatch")
            .iter()
            .all(|value| value.as_document().is_some())
    );
}

/// T055 aggregate half: a result over `limits.max_result` fails with
/// `limit_exceeded:result` instead of a truncated batch plus cursor.
#[tokio::test]
async fn aggregate_result_limit() {
    let limits = Limits {
        max_result: 1,
        ..Limits::default()
    };
    let lab = MongoLab::start_with(
        spacestorage_handler_mongodb::MongoDbAuth::bootstrap("demo", "demo", &["demo", "admin"]),
        LimitServices::with_fixed(Arc::new(SessionCounters::new()), limits),
    )
    .await;
    let mut conn = lab.connect().await;
    conn.authenticate("demo", "demo", "admin").await;
    seed(&mut conn).await;

    let reply = aggregate(&mut conn, "orders", Vec::new(), Some(1)).await;
    assert_eq!(reply.get_f64("ok").expect("ok"), 0.0, "{reply:?}");
    assert_eq!(reply.get_i32("code").expect("code"), 10335, "{reply:?}");
    assert!(
        reply
            .get_str("errmsg")
            .expect("errmsg")
            .contains("limit_exceeded:result"),
        "{reply:?}"
    );
    assert!(reply.get("cursor").is_none(), "no partial cursor: {reply:?}");
}

/// MDB-AGG-002 / FR-MDB-072/073: unlisted stages, `$lookup` with a foreign or
/// non-document `from`, `$unwind` options and `$push` modifiers are refused by
/// name with 40324 before anything executes or is written.
#[tokio::test]
async fn stage_refused() {
    let (_lab, mut conn) = authenticated_lab().await;
    seed(&mut conn).await;
    // A non-`document_store` sibling for the `$lookup` type refusal.
    let created = conn
        .command("demo", doc! {"create": "kvlookup", "type": "kv_store"})
        .await;
    assert_eq!(created.get_f64("ok").expect("ok"), 1.0, "{created:?}");

    let before = ids(&mut conn, "orders").await;

    let cases: Vec<(Vec<Document>, &str)> = vec![
        (vec![doc! {"$facet": {"a": []}}], "$facet"),
        (vec![doc! {"$graphLookup": {"from": "items"}}], "$graphLookup"),
        (vec![doc! {"$merge": {"into": "elsewhere"}}], "$merge"),
        (vec![doc! {"$out": "elsewhere"}], "$out"),
        (
            vec![doc! {"$lookup": {
                "from": {"db": "other", "coll": "items"},
                "localField": "item",
                "foreignField": "sku",
                "as": "joined",
            }}],
            "$lookup",
        ),
        (
            vec![doc! {"$lookup": {
                "from": "kvlookup",
                "localField": "item",
                "foreignField": "sku",
                "as": "joined",
            }}],
            "$lookup",
        ),
        (
            vec![doc! {"$lookup": {
                "from": "items",
                "localField": "item",
                "foreignField": "sku",
                "as": "joined",
                "pipeline": [],
            }}],
            "$lookup",
        ),
        (
            vec![doc! {"$unwind": {"path": "$tags", "preserveNullAndEmptyArrays": true}}],
            "preserveNullAndEmptyArrays",
        ),
        (
            vec![doc! {"$unwind": {"path": "$tags", "includeArrayIndex": "pos"}}],
            "includeArrayIndex",
        ),
        (
            vec![doc! {"$group": {
                "_id": "$cat",
                "items": {"$push": {"$each": ["$item"], "$slice": 1i32}},
            }}],
            "$slice",
        ),
    ];
    for (pipeline, name) in cases {
        let reply = aggregate(&mut conn, "orders", pipeline.clone(), None).await;
        assert_eq!(reply.get_f64("ok").expect("ok"), 0.0, "{name}: {reply:?}");
        assert_eq!(reply.get_i32("code").expect("code"), 40324, "{name}: {reply:?}");
        let errmsg = reply.get_str("errmsg").expect("errmsg");
        assert!(
            errmsg.contains(&format!("not_supported:{name}")),
            "refusal must name {name}: {errmsg}"
        );
        assert!(reply.get("cursor").is_none(), "{name}: {reply:?}");
    }

    // Nothing was written or removed, and `$out`/`$merge` targets stay absent.
    assert_eq!(ids(&mut conn, "orders").await, before);
    let elsewhere = conn
        .command("demo", find_filter("elsewhere", Document::new()))
        .await;
    assert!(
        first_batch(&elsewhere).is_empty(),
        "$out/$merge wrote nothing: {elsewhere:?}"
    );

    // A listed mixed update/aggregation path still works afterwards.
    let reply = aggregate(
        &mut conn,
        "orders",
        vec![doc! {"$count": "n"}],
        None,
    )
    .await;
    assert_eq!(reply.get_f64("ok").expect("ok"), 1.0, "{reply:?}");
    assert_eq!(int_field(&first_batch(&reply)[0], "n"), 3);
}
