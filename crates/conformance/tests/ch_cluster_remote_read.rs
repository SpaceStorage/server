//! `025` W4 T178 gate: remote read over `crates/internode` with tenant and
//! grant propagation (`FR-CH-126/131/237`).
//!
//! Every read runs through the real coordinator, the real fabric, the real
//! internode frame and a real `ColumnarEngine` per shard. The shard enforces its
//! own namespace and the caller's `014` grant bits before it executes; a
//! cross-tenant or under-privileged request is `497 ACCESS_DENIED` and leaves
//! the execution counter untouched. A shard with no ready replica is a named
//! `159` refusal, never a silent skip.

#![cfg(feature = "ch-cluster")]

mod support;

use support::ch_cluster::{assert_ok, exception, rows, ClusterLab};

use spacestorage_authz::Verb;
use spacestorage_columnar::distributed::{
    declaration_for, expand, DistributedReadRequest, DistributedShardResponse, RemoteAuthContext,
    ShardEndpoint,
};
use spacestorage_internode::registry;
use spacestorage_internode::{decode_frame, encode_frame};
use spacestorage_query::capability::ColumnarCatalog;
use spacestorage_query::relational::{LiteralValue, RelationalPlan};
use spacestorage_query::distributed::DISTRIBUTED_PLAN_VERSION;

const CREATE_EVENTS: &str =
    "CREATE TABLE events (id UInt64, v Int64) ENGINE = MergeTree() ORDER BY id";
const CREATE_DIST: &str = "CREATE TABLE dist (id UInt64, v Int64) \
     ENGINE = Distributed('lab', 'default', 'events')";

/// Boot a 2-shard lab, write disjoint rows into each shard's local `events`
/// table and declare the `dist` coordinator view.
async fn cluster_with_events() -> ClusterLab {
    let lab = ClusterLab::boot(2).await;
    for (index, values) in [(0usize, "(1, 10), (2, 20)"), (1usize, "(3, 30), (4, 40)")] {
        let mut session = lab.session(index);
        assert_ok(spacestorage_handler_clickhouse::execute_sql_async(&mut session, CREATE_EVENTS).await);
        assert_ok(
            spacestorage_handler_clickhouse::execute_sql_async(
                &mut session,
                &format!("INSERT INTO events VALUES {values}"),
            )
            .await,
        );
    }
    let mut session = lab.session(0);
    assert_ok(spacestorage_handler_clickhouse::execute_sql_async(&mut session, CREATE_DIST).await);
    lab
}

/// A distributed SELECT reads every shard and unions the complete results.
#[tokio::test]
async fn remote_read_unions_every_shard() {
    let lab = cluster_with_events().await;
    let mut session = lab.session(0);
    let mut got = rows(
        spacestorage_handler_clickhouse::execute_sql_async(&mut session, "SELECT id, v FROM dist")
            .await,
    );
    got.sort_by_key(|row| match &row[0] {
        LiteralValue::UInt(value) => *value,
        other => panic!("expected a UInt id, got {other:?}"),
    });
    assert_eq!(
        got,
        vec![
            vec![LiteralValue::UInt(1), LiteralValue::Int(10)],
            vec![LiteralValue::UInt(2), LiteralValue::Int(20)],
            vec![LiteralValue::UInt(3), LiteralValue::Int(30)],
            vec![LiteralValue::UInt(4), LiteralValue::Int(40)],
        ]
    );
    // Both shards executed exactly one fragment.
    assert_eq!(lab.total_executions(), 2);
}

/// A filter/project is shipped to each shard and applied there; the coordinator
/// unions the already-filtered rows.
#[tokio::test]
async fn filter_and_projection_are_applied_on_each_shard() {
    let lab = cluster_with_events().await;
    let mut session = lab.session(0);
    let mut got = rows(
        spacestorage_handler_clickhouse::execute_sql_async(
            &mut session,
            "SELECT id FROM dist WHERE v >= 20",
        )
        .await,
    );
    got.sort_by_key(|row| match &row[0] {
        LiteralValue::UInt(value) => *value,
        other => panic!("expected a UInt id, got {other:?}"),
    });
    assert_eq!(
        got,
        vec![
            vec![LiteralValue::UInt(2)],
            vec![LiteralValue::UInt(3)],
            vec![LiteralValue::UInt(4)],
        ]
    );
}

/// The caller's principal, namespace and grant bits are forwarded verbatim to
/// every shard.
#[tokio::test]
async fn principal_namespace_and_grants_are_forwarded() {
    let lab = cluster_with_events().await;
    let mut session = lab.session_as(0, "bob", "default");
    let got = rows(
        spacestorage_handler_clickhouse::execute_sql_async(&mut session, "SELECT id FROM dist").await,
    );
    assert_eq!(got.len(), 4, "both shards answered");
    for index in 0..2 {
        let forwarded = lab
            .endpoint(index)
            .last_request()
            .unwrap_or_else(|| panic!("shard {index} never received the fragment"));
        assert_eq!(forwarded.auth.principal, "bob");
        assert_eq!(forwarded.auth.namespace, "default");
        assert!(
            Verb::from_bits(forwarded.auth.grants).contains(Verb::READ),
            "the forwarded grants carry READ: {:?}",
            forwarded.auth.grants
        );
    }
}

fn fragment_plan(lab: &ClusterLab) -> RelationalPlan {
    let descriptor = lab
        .coordinator()
        .engine
        .table_info("default", Some("default"), "dist")
        .unwrap();
    let plan = support::ch::plan_for_tables(
        "SELECT id, v FROM dist",
        std::slice::from_ref(&descriptor),
        "default",
        "default",
    )
    .unwrap();
    let declaration = declaration_for(&descriptor).unwrap().unwrap();
    let topology = lab.coordinator().engine.cluster_topology("lab").unwrap();
    let expanded = expand(&plan, &declaration, &topology).unwrap();
    match expanded.root {
        spacestorage_query::relational::RelationalNode::Distributed(node) => {
            node.fragments[0].plan.clone()
        }
        other => panic!("expected Distributed, got {other:?}"),
    }
}

fn frame_request(
    shard: u32,
    plan: RelationalPlan,
    principal: &str,
    namespace: &str,
    grants: u16,
) -> Vec<u8> {
    let request = DistributedReadRequest {
        plan_version: DISTRIBUTED_PLAN_VERSION,
        shard,
        query_id: format!("gate-{shard}"),
        plan,
        auth: RemoteAuthContext {
            principal: principal.into(),
            namespace: namespace.into(),
            database: "default".into(),
            grants,
        },
    };
    encode_frame(
        registry::MSG_DISTRIBUTED_FRAGMENT,
        &serde_json::to_vec(&request).unwrap(),
    )
}

fn decode_response(reply: &[u8]) -> DistributedShardResponse {
    let (frame, used) = decode_frame(reply).unwrap();
    assert_eq!(used, reply.len());
    assert_eq!(frame.msg_type, registry::MSG_ACK);
    serde_json::from_slice(&frame.payload).unwrap()
}

/// A request for another tenant's namespace is `497` before the shard executes,
/// so a foreign table name never even resolves.
#[tokio::test]
async fn cross_tenant_read_is_refused_before_execution() {
    let lab = cluster_with_events().await;
    let plan = fragment_plan(&lab);
    let endpoint = lab.endpoint(0);
    let before = endpoint.executions();

    let framed = frame_request(0, plan, "eve", "tenant-b", Verb::READ.bits());
    let response = decode_response(&endpoint.read_frame(&framed).await.unwrap());
    assert!(!response.ok, "{response:?}");
    assert_eq!(response.error_code, 497, "{response:?}");
    assert_eq!(response.error_name, "access_denied", "{response:?}");
    assert!(
        response.error.unwrap_or_default().contains("tenant-b"),
        "the refusal names the foreign namespace without leaking rows"
    );
    assert_eq!(
        endpoint.executions(),
        before,
        "a cross-tenant request must not reach the execution step"
    );
}

/// A caller without `READ` is refused before execution.
#[tokio::test]
async fn missing_read_grant_is_refused_before_execution() {
    let lab = cluster_with_events().await;
    let plan = fragment_plan(&lab);
    let endpoint = lab.endpoint(0);
    let before = endpoint.executions();

    let framed = frame_request(0, plan, "writer", "default", Verb::WRITE.bits());
    let response = decode_response(&endpoint.read_frame(&framed).await.unwrap());
    assert!(!response.ok, "{response:?}");
    assert_eq!(response.error_code, 497, "{response:?}");
    assert_eq!(
        endpoint.executions(),
        before,
        "an under-privileged request must not reach the execution step"
    );
}

/// The exact grant bits are forwarded; the shard never widens them.
#[tokio::test]
async fn exact_grant_bits_are_never_widened() {
    let lab = cluster_with_events().await;
    let plan = fragment_plan(&lab);
    let endpoint = lab.endpoint(0);
    let grants = Verb::READ.bits() | Verb::WRITE.bits();

    let framed = frame_request(0, plan, "reader", "default", grants);
    let response = decode_response(&endpoint.read_frame(&framed).await.unwrap());
    assert!(response.ok, "a READ request executes: {response:?}");
    assert_eq!(response.rows.len(), 2, "shard 0 has two rows");
    let forwarded = endpoint.last_request().expect("the shard recorded the request");
    assert_eq!(forwarded.auth.grants, grants, "grant bits are forwarded exactly");
}

/// A shard with no ready replica fails the whole statement, naming the shard.
#[tokio::test]
async fn unavailable_shard_is_a_named_refusal_before_any_shard_runs() {
    let lab = cluster_with_events().await;
    lab.set_member_status(1, spacestorage_controlplane::cluster::MemberStatus::Dead)
        .await;
    let mut session = lab.session(0);
    let refusal = exception(
        spacestorage_handler_clickhouse::execute_sql_async(&mut session, "SELECT id FROM dist").await,
    );
    assert_eq!(refusal.code, 159, "{refusal:?}");
    assert_eq!(refusal.name, "TIMEOUT_EXCEEDED", "{refusal:?}");
    assert!(
        refusal.message.contains("shard_unavailable"),
        "the refusal is named: {:?}",
        refusal.message
    );
    assert!(
        refusal.message.contains("shard 1"),
        "the refusal names the failed shard: {:?}",
        refusal.message
    );
    assert_eq!(
        lab.total_executions(),
        0,
        "a shard-down topology refuses before contacting the healthy shard"
    );
}

/// A shard whose endpoint is detached from the fabric is a named `159`, never a
/// silent skip that returns only the reachable shards.
#[tokio::test]
async fn detached_endpoint_is_a_named_refusal_not_a_silent_skip() {
    let lab = cluster_with_events().await;
    lab.fabric.detach(lab.nodes[1].id);
    let mut session = lab.session(0);
    let refusal = exception(
        spacestorage_handler_clickhouse::execute_sql_async(&mut session, "SELECT id FROM dist").await,
    );
    assert_eq!(refusal.code, 159, "{refusal:?}");
    assert!(
        refusal.message.contains("shard_unavailable") && refusal.message.contains("shard 1"),
        "the refusal names the unreachable shard: {:?}",
        refusal.message
    );
}
