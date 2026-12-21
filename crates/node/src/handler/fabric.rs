//! Real internode / replication accept loops (012) replacing stub_cluster.

use crate::handler::ClientStream;
use async_trait::async_trait;
use spacestorage_internode::{
    CURRENT_VERSION, FabricRuntime, decode_frame, encode_frame, registry,
};
use spacestorage_membership::{JoinRequest, MembershipService};
use spacestorage_replication::DurableAccept;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use super::Handler;

pub struct InternodeHandler {
    pub fabric: Arc<FabricRuntime>,
    pub membership: Arc<tokio::sync::RwLock<Option<Arc<MembershipService>>>>,
    pub tenancy: Arc<spacestorage_tenancy::Tenancy>,
    /// The `023` search engine, when the release profile wires one. A peer
    /// search (`MSG_SEARCH_QUERY`) answers from this engine.
    pub search: Option<Arc<spacestorage_search::index::IndexEngine>>,
}

pub struct ReplicationHandler {
    pub fabric: Arc<FabricRuntime>,
    pub durable: Arc<DurableAccept>,
}

#[async_trait]
impl Handler for InternodeHandler {
    fn name(&self) -> &str {
        "internode"
    }

    fn kind(&self) -> &str {
        "cluster"
    }

    fn owner(&self) -> &str {
        "012-internode-and-time"
    }

    async fn serve(&self, stream: ClientStream, cancel: CancellationToken) {
        serve_framed(
            stream,
            cancel,
            &self.fabric,
            Some(Arc::clone(&self.membership)),
            None,
            Some(Arc::clone(&self.tenancy)),
            self.search.as_ref().map(Arc::clone),
        )
        .await;
    }
}

#[async_trait]
impl Handler for ReplicationHandler {
    fn name(&self) -> &str {
        "replication"
    }

    fn kind(&self) -> &str {
        "cluster"
    }

    fn owner(&self) -> &str {
        "012-internode-and-time"
    }

    async fn serve(&self, stream: ClientStream, cancel: CancellationToken) {
        serve_framed(
            stream,
            cancel,
            &self.fabric,
            None,
            Some(Arc::clone(&self.durable)),
            None,
            None,
        )
        .await;
    }
}

async fn serve_framed(
    mut stream: ClientStream,
    cancel: CancellationToken,
    fabric: &FabricRuntime,
    membership: Option<Arc<tokio::sync::RwLock<Option<Arc<MembershipService>>>>>,
    durable: Option<Arc<DurableAccept>>,
    tenancy: Option<Arc<spacestorage_tenancy::Tenancy>>,
    search: Option<Arc<spacestorage_search::index::IndexEngine>>,
) {
    // First frame MUST be auth: msg_type 0 with secret bytes as payload.
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let mut authed = false;
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            r = stream.read(&mut tmp) => {
                match r {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&tmp[..n]);
                        while let Ok((frame, consumed)) = decode_frame(&buf) {
                            buf.drain(..consumed);
                            if !authed {
                                if !fabric.verify_presented_secret(&frame.payload) {
                                    debug!("internode auth refused");
                                    break;
                                }
                                authed = true;
                                let _ = stream.write_all(&encode_frame(registry::MSG_ACK, br#"{"ok":true}"#)).await;
                                continue;
                            }
                            if let Some(accept) = durable.as_ref() {
                                // T071: durable:true only after SourceLog::append_durable (spawn_blocking fsync).
                                match accept.accept_payload(frame.payload.clone()).await {
                                    Ok(ack) => {
                                        let _ = stream.write_all(&encode_frame(registry::MSG_ACK, &ack)).await;
                                    }
                                    Err(e) => {
                                        debug!(error = %e, "replication durable append failed");
                                        let err = format!(r#"{{"ok":false,"error":"{e}"}}"#);
                                        let _ = stream.write_all(&encode_frame(registry::MSG_ACK, err.as_bytes())).await;
                                    }
                                }
                            } else {
                                handle_control(
                                    fabric,
                                    membership.as_ref(),
                                    tenancy.as_deref(),
                                    search.as_deref(),
                                    &mut stream,
                                    frame.msg_type,
                                    &frame.payload,
                                )
                                .await;
                            }
                            let _ = CURRENT_VERSION;
                        }
                        if !authed && buf.len() > 1 << 20 {
                            break;
                        }
                    }
                }
            }
        }
        if !authed && cancel.is_cancelled() {
            break;
        }
    }
}

async fn handle_control(
    fabric: &FabricRuntime,
    membership: Option<&Arc<tokio::sync::RwLock<Option<Arc<MembershipService>>>>>,
    tenancy: Option<&spacestorage_tenancy::Tenancy>,
    search: Option<&spacestorage_search::index::IndexEngine>,
    stream: &mut ClientStream,
    msg_type: u16,
    payload: &[u8],
) {
    if msg_type == registry::MSG_QUOTA_DELTA {
        if let Some(tenancy) = tenancy {
            if let Ok(delta) = serde_json::from_slice::<spacestorage_internode::QuotaDelta>(payload)
            {
                let _ = tenancy.usage.apply_delta(&delta);
            }
        }
        let _ = stream
            .write_all(&encode_frame(registry::MSG_ACK, br#"{"ok":true}"#))
            .await;
        return;
    }
    if msg_type == registry::MSG_HEARTBEAT {
        if let Ok(peer) = std::str::from_utf8(payload) {
            fabric.fd.note_heartbeat(peer.trim());
        }
        let _ = stream
            .write_all(&encode_frame(registry::MSG_ACK, br#"{"ok":true}"#))
            .await;
        return;
    }
    if msg_type == registry::MSG_JOIN_REQUEST {
        let ack_bytes = match handle_join_request(membership, payload).await {
            Ok(bytes) => bytes,
            Err(e) => {
                debug!(error = %e, "join request failed");
                serde_json::to_vec(&spacestorage_membership::JoinAck::Refused { code: e })
                    .unwrap_or_else(|_| br#"{"status":"refused","code":"internal"}"#.to_vec())
            }
        };
        let _ = stream
            .write_all(&encode_frame(registry::MSG_JOIN_ACK, &ack_bytes))
            .await;
        return;
    }
    if msg_type == registry::MSG_RAFT_FORWARD {
        if let Some(handler) = fabric.raft_handler() {
            match handler.handle_app_forward(payload).await {
                Ok(resp_body) => {
                    let _ = stream
                        .write_all(&encode_frame(registry::MSG_ACK, &resp_body))
                        .await;
                }
                Err(e) => {
                    debug!(error = %e, "raft forward failed");
                    let err = format!(
                        r#"{{"ok":false,"error":{}}}"#,
                        serde_json::to_string(&e).unwrap_or_else(|_| "\"error\"".into())
                    );
                    let _ = stream
                        .write_all(&encode_frame(registry::MSG_ACK, err.as_bytes()))
                        .await;
                }
            }
        } else {
            let _ = stream.write_all(&encode_frame(
                registry::MSG_ACK,
                br#"{"ok":false,"error":"raft_forward_unmounted"}"#,
            )).await;
        }
        return;
    }
    // 006: Raft peer RPCs (Vote/Append/Snapshot) — dispatch into openraft when mounted.
    if let Some(kind) = spacestorage_internode::RaftRpcKind::from_msg_type(msg_type) {
        if let Some(handler) = fabric.raft_handler() {
            match handler.handle_raft(kind, payload).await {
                Ok(resp_body) => {
                    let _ = stream
                        .write_all(&encode_frame(registry::MSG_ACK, &resp_body))
                        .await;
                }
                Err(e) => {
                    debug!(error = %e, "raft peer rpc failed");
                    let err = format!(
                        r#"{{"ok":false,"error":{}}}"#,
                        serde_json::to_string(&e).unwrap_or_else(|_| "\"error\"".into())
                    );
                    let _ = stream
                        .write_all(&encode_frame(registry::MSG_ACK, err.as_bytes()))
                        .await;
                }
            }
        } else {
            // No control-plane mount yet: acknowledge wire framing only.
            let _ = stream
                .write_all(&encode_frame(
                    registry::MSG_ACK,
                    br#"{"ok":true,"raft":"accepted"}"#,
                ))
                .await;
        }
        return;
    }
    // 023 T200: a peer search answers from the one search engine, in the same
    // envelope the client expects (`{ok, response}` or `{ok:false, error}`).
    if msg_type == registry::MSG_SEARCH_QUERY {
        let answer = match search {
            Some(engine) => spacestorage_search::federation::peer::answer(engine, payload).await,
            None => br#"{"ok":false,"error":"[peer_unavailable] this node has no search engine"}"#
                .to_vec(),
        };
        let _ = stream
            .write_all(&encode_frame(registry::MSG_ACK, &answer))
            .await;
        return;
    }
    if !registry::is_known(msg_type) {
        let _ = stream
            .write_all(&encode_frame(
                registry::MSG_ACK,
                registry::unknown_ack_payload(),
            ))
            .await;
        return;
    }
    let _ = stream
        .write_all(&encode_frame(registry::MSG_ACK, br#"{"ok":true}"#))
        .await;
}

async fn handle_join_request(
    membership: Option<&Arc<tokio::sync::RwLock<Option<Arc<MembershipService>>>>>,
    payload: &[u8],
) -> Result<Vec<u8>, String> {
    let Some(slot) = membership else {
        return Err("membership_unavailable".into());
    };
    let guard = slot.read().await;
    let Some(svc) = guard.as_ref() else {
        return Err("membership_unavailable".into());
    };
    let req: JoinRequest =
        serde_json::from_slice(payload).map_err(|e| format!("join_decode:{e}"))?;
    let ack = svc.apply_join(req).map_err(|e| e.to_string())?;
    serde_json::to_vec(&ack).map_err(|e| e.to_string())
}
