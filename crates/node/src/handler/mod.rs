use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::sync::CancellationToken;

/// Accepted connection after optional TLS termination (FR-027: no plaintext fallback).
pub trait IoStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> IoStream for T {}

pub type ClientStream = Box<dyn IoStream>;

#[async_trait]
pub trait Handler: Send + Sync {
    fn name(&self) -> &str;
    fn kind(&self) -> &str {
        "protocol"
    }
    fn owner(&self) -> &str {
        "01-runtime-cli-api"
    }
    async fn serve(&self, stream: ClientStream, cancel: CancellationToken);

    /// Entrypoint-aware serve (syslog 1:1 bind). Default ignores the name.
    async fn serve_named(
        &self,
        stream: ClientStream,
        cancel: CancellationToken,
        _entrypoint: &str,
    ) {
        self.serve(stream, cancel).await
    }

    /// Dialect copied onto each new client session. `None` for non-protocol handlers.
    fn dialect(&self) -> Option<spacestorage_compat::DialectProfile> {
        None
    }

    /// One statement through the handler the node registered, on `session`.
    /// `None` when this handler has no SQL path.
    fn try_exec_sql(&self, _session: &str, _sql: &str) -> Option<Result<(), (String, String)>> {
        None
    }
}

/// Dialect every client protocol on this process speaks.
pub(crate) fn client_dialect() -> spacestorage_compat::DialectProfile {
    spacestorage_compat::profile_from_release(crate::CLIENT_RELEASE)
        .expect("CLIENT_RELEASE maps to a dialect")
}

pub struct HandlerRegistry {
    handlers: HashMap<String, Arc<dyn Handler>>,
}

impl HandlerRegistry {
    pub fn new() -> Self {
        Self {
            handlers: HashMap::new(),
        }
    }

    pub fn register(&mut self, h: Arc<dyn Handler>) -> Result<(), String> {
        let name = h.name().to_string();
        if self.handlers.contains_key(&name) {
            return Err(format!("duplicate handler '{name}'"));
        }
        self.handlers.insert(name, h);
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Handler>> {
        self.handlers.get(name).cloned()
    }

    pub fn names(&self) -> Vec<String> {
        let mut v: Vec<_> = self.handlers.keys().cloned().collect();
        v.sort();
        v
    }
}

impl Default for HandlerRegistry {
    fn default() -> Self {
        Self::new()
    }
}

pub mod admin_http;
pub mod admin_tcp;
pub mod console_backend;
pub mod controlplane_namespaces;
pub mod echo;
pub mod fabric;
pub mod live_map;
pub mod postgresql;
pub mod redis;
pub mod session_auth;
pub mod stub_cluster;
pub mod ui_reads;

pub mod cassandra;
pub mod clickhouse;
pub mod elasticsearch;
pub mod prometheus;
pub mod s3;
pub mod syslog;
pub mod webdav;

#[cfg(test)]
mod vector_wiring_tests {
    use std::sync::{Arc, RwLock};

    use spacestorage_query::capability::SharedVectorCapability;
    use spacestorage_types::ContainerCatalog;

    use super::{elasticsearch, postgresql, redis};

    /// 020 T108 (FR-133): the node constructs **one** vector engine and injects
    /// the very same handle into every protocol session, so a collection created
    /// in one dialect is reachable in all four.
    #[test]
    fn node_injects_one_shared_vector_engine_into_every_dialect() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let engine: SharedVectorCapability = Arc::new(spacestorage_vector::VectorEngine::new());

        let pg = postgresql::PostgresqlPortHandler::new(Arc::clone(&cat))
            .with_vector(Arc::clone(&engine));
        let rd = redis::RedisPortHandler::new(Arc::clone(&cat)).with_vector(Arc::clone(&engine));
        let es = elasticsearch::ElasticsearchPortHandler::new(Arc::clone(&cat))
            .with_vector(Arc::clone(&engine));

        for (name, wired) in [
            ("postgresql", pg.wired_vector()),
            ("redis", rd.wired_vector()),
            ("elasticsearch", es.wired_vector()),
        ] {
            let wired = wired.unwrap_or_else(|| panic!("{name} has no wired vector engine"));
            assert!(
                Arc::ptr_eq(wired, &engine),
                "{name} must share the node's single vector engine"
            );
        }
    }
}

#[cfg(test)]
mod timeseries_wiring_tests {
    use std::sync::{Arc, RwLock};

    use spacestorage_query::SharedTimeseriesOps;
    use spacestorage_timeseries::{EngineConfig, FixedClock, TimeSeriesEngine};
    use spacestorage_types::{ContainerCatalog, ContainerSchema, Field, ValueDomain};

    use super::{cassandra, clickhouse, s3, webdav};

    fn schema() -> ContainerSchema {
        ContainerSchema {
            fields: vec![
                Field {
                    name: "ts".into(),
                    domain: ValueDomain::Timestamp,
                    nullable: false,
                },
                Field {
                    name: "value".into(),
                    domain: ValueDomain::Float64,
                    nullable: false,
                },
            ],
        }
    }

    /// `021` T180 (FR-116): the node constructs **one** time-series engine and
    /// injects the very same handle into every dialect session, so a series
    /// written through CQL is read through Prometheus, ClickHouse, S3 and WebDAV.
    #[tokio::test]
    async fn node_injects_one_shared_timeseries_engine_into_every_dialect() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let engine = TimeSeriesEngine::open_memory(
            EngineConfig::new("demo", "metrics", schema()),
            Arc::new(FixedClock::new(0)),
        )
        .await
        .expect("open memory time-series engine");
        let engine: SharedTimeseriesOps = Arc::new(engine);

        let cql = cassandra::CassandraPortHandler::new(Arc::clone(&cat))
            .with_timeseries(Arc::clone(&engine));
        let ch = clickhouse::ClickHousePortHandler::new(Arc::clone(&cat))
            .with_timeseries(Arc::clone(&engine));
        let ch_http = clickhouse::ClickHouseHttpPortHandler::new(Arc::clone(&cat))
            .with_timeseries(Arc::clone(&engine));
        let s3p = s3::S3PortHandler::new(Arc::clone(&cat)).with_timeseries(Arc::clone(&engine));
        let dav =
            webdav::WebDavPortHandler::new(Arc::clone(&cat)).with_timeseries(Arc::clone(&engine));

        for (name, wired) in [
            ("cassandra", cql.wired_timeseries()),
            ("clickhouse", ch.wired_timeseries()),
            ("clickhouse-http", ch_http.wired_timeseries()),
            ("s3", s3p.wired_timeseries()),
            ("webdav", dav.wired_timeseries()),
        ] {
            let wired = wired.unwrap_or_else(|| panic!("{name} has no wired timeseries engine"));
            assert!(
                Arc::ptr_eq(wired, &engine),
                "{name} must share the node's single timeseries engine"
            );
        }
    }
}
