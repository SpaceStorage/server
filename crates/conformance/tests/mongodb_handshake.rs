//! MongoDB handshake conformance (`026` T027, T028).
//!
//! A standalone reply: no replica-set directory, no sharding marker, no
//! logical-session or cluster-time fields, and **no** `compression` field at all.

mod support;

use std::sync::Arc;

use spacestorage_compat::{LimitServices, Limits, SessionCounters};
use spacestorage_handler_mongodb::bson::Bson;
use support::mongodb_live::MongoLab;

fn limits_with(max_value: u64, max_query_text: u64) -> LimitServices {
    LimitServices::with_fixed(
        Arc::new(SessionCounters::new()),
        Limits {
            max_value,
            max_query_text,
            ..Default::default()
        },
    )
}

/// MDB-HS-001 / FR-MDB-010/004/104: both spellings return the same standalone
/// document with live, derived size caps.
#[tokio::test]
async fn standalone_hello() {
    let lab = MongoLab::start_with(
        spacestorage_handler_mongodb::MongoDbAuth::bootstrap("demo", "demo", &["demo", "admin"]),
        limits_with(4 * 1024 * 1024, 1024 * 1024),
    )
    .await;
    let mut conn = lab.connect().await;
    for command in ["hello", "isMaster"] {
        let reply = conn
            .command("admin", spacestorage_handler_mongodb::bson::doc! { (command): 1i32 })
            .await;
        assert_eq!(reply.get_f64("ok").unwrap(), 1.0, "{command}: {reply:?}");
        assert!(reply.get_bool("isWritablePrimary").unwrap(), "{command}");
        assert!(reply.get_bool("ismaster").unwrap(), "{command}");
        assert!(
            (6..=17).contains(&reply.get_i32("minWireVersion").unwrap()),
            "{command}"
        );
        assert!((6..=17).contains(&reply.get_i32("maxWireVersion").unwrap()));

        for absent in [
            "setName",
            "hosts",
            "passives",
            "arbiters",
            "msg",
            "logicalSessionTimeoutMinutes",
            "$clusterTime",
            "operationTime",
        ] {
            assert!(!reply.contains_key(absent), "{command}: {absent} present");
        }
        // Absence, not `compression: []`.
        assert!(
            !reply.contains_key("compression"),
            "{command}: compression must be absent"
        );

        let max_bson = 1024 * 1024;
        assert_eq!(reply.get_i32("maxBsonObjectSize").unwrap(), max_bson);
        assert_eq!(reply.get_i32("maxMessageSizeBytes").unwrap(), 1024 * 1024);
        assert_eq!(reply.get_i32("maxWriteBatchSize").unwrap(), 1000);
        // The advertised document cap is the effective one, not the 16 MiB
        // MongoDB constant.
        assert_ne!(max_bson, 16 * 1024 * 1024);
    }
}

/// MDB-HS-002 / FR-MDB-011: `buildInfo` and `ping` need no user database and
/// invent no topology.
#[tokio::test]
async fn build_info_ping() {
    let lab = MongoLab::start().await;
    let mut conn = lab.connect().await;

    let info = conn
        .command(
            "admin",
            spacestorage_handler_mongodb::bson::doc! { "buildInfo": 1i32 },
        )
        .await;
    assert_eq!(info.get_f64("ok").unwrap(), 1.0);
    assert_eq!(
        info.get_array("modules").unwrap(),
        &Vec::<Bson>::new(),
        "modules must be an empty array"
    );
    for absent in ["setName", "hosts", "msg", "shardName"] {
        assert!(!info.contains_key(absent), "{absent} present in buildInfo");
    }

    let ping = conn
        .command(
            "admin",
            spacestorage_handler_mongodb::bson::doc! { "ping": 1i32 },
        )
        .await;
    assert_eq!(ping, spacestorage_handler_mongodb::bson::doc! { "ok": 1.0f64 });
}
