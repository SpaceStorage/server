//! Ingest append through the one commit service (`030` T027).
//!
//! The append is asynchronous and acknowledges only after `commit()` returned
//! `Ok`. Before `030` this wrote the row directly with `cat.put`, which counted
//! a local append as durable; there is no such path left here.

use spacestorage_commit::{CommitRequest, CommitService, Mutation};
use spacestorage_ingest::{APPLICATION_INGEST, AppendAck, LogRecord};
use spacestorage_query::ensure_container;
use spacestorage_types::ContainerCatalog;
use std::sync::{Arc, RwLock};
use uuid::Uuid;

pub type SharedCatalog = Arc<RwLock<ContainerCatalog>>;

/// Ensure the target exists as a document store and commit one row.
///
/// `commit` is `None` only in the first-binary profile, which installs no commit
/// service (see [`crate::commit::service_for`]); that profile keeps the
/// synchronous catalog path, and it is the only place in this file that names
/// `cat.put`.
pub async fn append_log_record(
    catalog: &SharedCatalog,
    commit: Option<Arc<dyn CommitService>>,
    namespace: &str,
    container: &str,
    rec: LogRecord,
) -> AppendAck {
    if let Err(e) = ensure_container(catalog, commit.as_ref(), namespace, container, "doc").await {
        tracing::warn!(error=%e, application=%APPLICATION_INGEST, "ingest ensure failed");
        return AppendAck { durable: false };
    }
    let key = format!(
        "{}:{}",
        rec.kafka_offset
            .map(|o| o.to_string())
            .unwrap_or_else(|| Uuid::now_v7().to_string()),
        Uuid::now_v7()
    );
    let bytes = serde_json::to_vec(&rec.to_json()).unwrap_or_default();

    let Some(service) = commit else {
        // First-binary profile only: no commit service exists, so the local
        // catalog write is the acknowledgement.
        let mut cat = match catalog.write() {
            Ok(guard) => guard,
            Err(_) => return AppendAck { durable: false },
        };
        let id = match cat.describe(namespace, container) {
            Ok(c) => c.id,
            Err(e) => {
                tracing::warn!(error=%e, "ingest describe failed");
                return AppendAck { durable: false };
            }
        };
        return match cat.put(id, &key, bytes) {
            Ok(()) => AppendAck { durable: true },
            Err(e) => {
                tracing::warn!(error=%e, application=%APPLICATION_INGEST, "ingest put failed");
                AppendAck { durable: false }
            }
        };
    };

    // No catalog guard is held across this await.
    match service
        .commit(CommitRequest {
            namespace: namespace.to_string(),
            container: container.to_string(),
            key: key.into_bytes(),
            mutation: Mutation::Put(bytes),
            // The product write default over the committed replica view.
            level: None,
            idempotency: None,
            expected: None,
            leadership: None,
        })
        .await
    {
        // The commit already projected the row; a second write here would be a
        // local acknowledgement path.
        Ok(_) => AppendAck { durable: true },
        Err(e) => {
            tracing::warn!(error=%e, application=%APPLICATION_INGEST, "ingest commit failed");
            AppendAck { durable: false }
        }
    }
}

/// The async append the Kafka consumer awaits.
pub fn append_fn(
    catalog: SharedCatalog,
    commit: Option<Arc<dyn CommitService>>,
    namespace: String,
    container: String,
) -> spacestorage_ingest::kafka::AppendFn {
    Arc::new(move |rec: LogRecord| {
        let catalog = Arc::clone(&catalog);
        let commit = commit.clone();
        let namespace = namespace.clone();
        let container = container.clone();
        Box::pin(
            async move { append_log_record(&catalog, commit, &namespace, &container, rec).await },
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use spacestorage_clocks::HlcStamp;
    use spacestorage_commit::{
        CommitError, Committed, CommittedVersion, ReadRequest, ReadResult, ReplicaView,
    };
    use spacestorage_types::ContainerId;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A commit service that records calls and returns a scripted result.
    struct StubCommit {
        calls: AtomicU32,
        /// `true` → `Ok`, `false` → `QuorumMiss`.
        succeeds: bool,
    }

    #[async_trait]
    impl CommitService for StubCommit {
        async fn commit(&self, req: CommitRequest) -> Result<Committed, CommitError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if !self.succeeds {
                return Err(CommitError::QuorumMiss {
                    level: spacestorage_placement::QuorumLevel::Two,
                    required: 2,
                    durable_acks: 1,
                    non_durable_acks: 0,
                    misses: vec![Uuid::from_u128(3)],
                    attempts: 2,
                });
            }
            Ok(Committed {
                container_id: Uuid::from_u128(1),
                key: req.key,
                version: CommittedVersion {
                    op_id: Uuid::from_u128(2),
                    hlc: HlcStamp {
                        domain_id: "default".into(),
                        physical_micros: 1,
                        logical: 0,
                        node_id: Uuid::from_u128(3),
                    },
                    tombstone: false,
                    token: None,
                },
                durable_acks: 2,
                required: 2,
                non_durable_acks: 0,
                applied_level: spacestorage_placement::QuorumLevel::Two,
                crash_durable: true,
                interim: spacestorage_commit::Interim::None,
                idempotent_replay: false,
                attempts: 1,
            })
        }

        async fn read_point(&self, _req: ReadRequest) -> Result<ReadResult, CommitError> {
            Err(CommitError::ContainerNotFound)
        }

        async fn replica_view(
            &self,
            _namespace: &str,
            _container: &str,
        ) -> Result<ReplicaView, CommitError> {
            Err(CommitError::ContainerNotFound)
        }

        async fn create_container(
            &self,
            def: spacestorage_types::ContainerDefinitionRecord,
        ) -> Result<ContainerId, CommitError> {
            Ok(spacestorage_types::container_id_for(
                &def.namespace,
                &def.name,
            ))
        }

        async fn drop_container(
            &self,
            _namespace: &str,
            _container: &str,
        ) -> Result<(), CommitError> {
            Err(CommitError::ContainerNotCommitted)
        }
    }

    fn catalog() -> SharedCatalog {
        Arc::new(RwLock::new(ContainerCatalog::complete_product()))
    }

    fn record() -> LogRecord {
        LogRecord {
            message: "hello".into(),
            kafka_offset: Some(7),
            ..LogRecord::default()
        }
    }

    #[tokio::test]
    async fn a_durable_ack_comes_from_the_commit_and_not_from_a_local_put() {
        let catalog = catalog();
        let service = Arc::new(StubCommit {
            calls: AtomicU32::new(0),
            succeeds: true,
        });
        let service_trait: Arc<dyn CommitService> = service.clone();
        let ack =
            append_log_record(&catalog, Some(service_trait), "acme", "events", record()).await;
        assert!(ack.durable, "the commit returned Ok");
        assert_eq!(service.calls.load(Ordering::SeqCst), 1);

        // The projection is the commit's job: nothing was written through the
        // synchronous path.
        let guard = catalog.read().unwrap();
        let id = guard.describe("acme", "events").expect("container").id;
        assert!(
            guard.keys(id).expect("keys").is_empty(),
            "no local row was inserted outside the commit"
        );
    }

    #[tokio::test]
    async fn a_failed_commit_is_not_acknowledged_as_durable() {
        let catalog = catalog();
        let service = Arc::new(StubCommit {
            calls: AtomicU32::new(0),
            succeeds: false,
        });
        let service_trait: Arc<dyn CommitService> = service.clone();
        let ack =
            append_log_record(&catalog, Some(service_trait), "acme", "events", record()).await;
        assert!(!ack.durable, "a quorum miss is never durable");
        assert_eq!(service.calls.load(Ordering::SeqCst), 1);
        let guard = catalog.read().unwrap();
        let id = guard.describe("acme", "events").expect("container").id;
        assert!(guard.keys(id).expect("keys").is_empty());
    }
}
