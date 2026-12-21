//! Daemon mounts for the vector and time-series engines.
//!
//! Handlers are registered in [`crate::Node::new`] before storage restore, so
//! both engines are published through slots / a shared registry that startup
//! fills before `NodeState::Ready`. A request that arrives while a slot is
//! empty is a named refusal, never a silent empty success.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use spacestorage_handler_prometheus::EngineRegistry;
use spacestorage_query::capability::{
    SharedTimeseriesOps, SharedVectorCapability, TimeseriesCapability, VectorCapability,
};
use spacestorage_query::{ExecError, QueryResult, TimeseriesOps};
use spacestorage_timeseries::{EngineConfig, TimeSeriesEngine, WallClock};
use spacestorage_types::{ContainerCatalog, L3Model, StorageModeChoice};
use spacestorage_vector::VectorEngine;

/// Vector capability that reads the node slot filled during startup.
pub struct SlotVectorCapability {
    slot: Arc<RwLock<Option<Arc<VectorEngine>>>>,
}

impl SlotVectorCapability {
    pub fn new(slot: Arc<RwLock<Option<Arc<VectorEngine>>>>) -> Self {
        Self { slot }
    }

    fn engine(&self) -> Option<Arc<VectorEngine>> {
        self.slot.read().ok().and_then(|guard| guard.clone())
    }
}

impl VectorCapability for SlotVectorCapability {
    fn supports(&self, type_name: &str, op: &str) -> bool {
        self.engine()
            .map(|engine| engine.supports(type_name, op))
            .unwrap_or(false)
    }

    fn dispatch(
        &self,
        namespace: &str,
        container: &str,
        type_name: &str,
        op: &str,
        args: &str,
    ) -> Result<QueryResult, ExecError> {
        match self.engine() {
            Some(engine) => engine.dispatch(namespace, container, type_name, op, args),
            None => Err(ExecError::NotSupported(
                "vector_engine_unavailable".into(),
            )),
        }
    }
}

/// Multi-container time-series handle shared by Prometheus and the dialects.
#[derive(Clone)]
pub struct TimeseriesHub {
    pub registry: EngineRegistry,
    catalog: Arc<RwLock<ContainerCatalog>>,
    data_dir: Option<PathBuf>,
}

impl TimeseriesHub {
    pub fn new(
        registry: EngineRegistry,
        catalog: Arc<RwLock<ContainerCatalog>>,
        data_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            registry,
            catalog,
            data_dir,
        }
    }

    fn engine(&self, container: &str) -> Result<Arc<TimeSeriesEngine>, ExecError> {
        self.registry.get(container).ok_or_else(|| {
            ExecError::NotSupported(format!(
                "timeseries_container: '{container}' is not served by this node"
            ))
        })
    }

    /// Open every catalog `timeseries` container that is not yet registered.
    pub async fn reconcile(&self) -> Result<usize, String> {
        let containers: Vec<(String, String, Option<spacestorage_types::ContainerSchema>, StorageModeChoice)> = {
            let catalog = self
                .catalog
                .read()
                .map_err(|error| format!("catalog lock: {error}"))?;
            catalog
                .list()
                .filter(|container| container.model == L3Model::TimeSeries)
                .map(|container| {
                    (
                        container.namespace.as_str().to_string(),
                        container.name.as_str().to_string(),
                        container.schema.clone(),
                        container.mode,
                    )
                })
                .collect()
        };
        let mut opened = 0usize;
        for (namespace, name, schema, mode) in containers {
            if self.registry.get(&name).is_some() {
                continue;
            }
            let Some(schema) = schema else {
                return Err(format!(
                    "timeseries_container: '{namespace}.{name}' has no schema"
                ));
            };
            let engine = open_container_engine(
                &namespace,
                &name,
                schema,
                mode,
                self.data_dir.as_deref(),
            )
            .await?;
            self.registry.insert(name, Arc::new(engine));
            opened += 1;
        }
        Ok(opened)
    }
}

async fn open_container_engine(
    namespace: &str,
    name: &str,
    schema: spacestorage_types::ContainerSchema,
    mode: StorageModeChoice,
    data_dir: Option<&Path>,
) -> Result<TimeSeriesEngine, String> {
    let mut config = EngineConfig::new(namespace, name, schema).with_mode(mode);
    let clock: Arc<dyn spacestorage_timeseries::TimeSource> = Arc::new(WallClock);
    match (mode, data_dir) {
        (StorageModeChoice::Memory, _) | (_, None) => TimeSeriesEngine::open_memory(config, clock)
            .await
            .map_err(|error| error.to_string()),
        (StorageModeChoice::Hybrid, Some(root)) => {
            let dir = root.join("timeseries").join(namespace).join(name);
            TimeSeriesEngine::open_hybrid(config, dir, clock)
                .await
                .map_err(|error| error.to_string())
        }
        (_, Some(root)) => {
            config = config.with_mode(StorageModeChoice::Persistent);
            let dir = root.join("timeseries").join(namespace).join(name);
            TimeSeriesEngine::open_persistent(config, dir, clock)
                .await
                .map_err(|error| error.to_string())
        }
    }
}

impl TimeseriesCapability for TimeseriesHub {
    fn supports(&self, type_name: &str, op: &str) -> bool {
        matches!(
            type_name,
            spacestorage_types::TIMESERIES_TYPE | spacestorage_types::TIMESERIES_SEGMENT_TYPE
        ) && matches!(
            op.to_ascii_lowercase().as_str(),
            "range" | "last" | "aggregate_window" | "eval"
        )
    }

    fn dispatch(
        &self,
        namespace: &str,
        container: &str,
        type_name: &str,
        op: &str,
        args: &str,
    ) -> Result<QueryResult, ExecError> {
        TimeseriesCapability::dispatch(
            self.engine(container)?.as_ref(),
            namespace,
            container,
            type_name,
            op,
            args,
        )
    }
}

#[async_trait::async_trait]
impl TimeseriesOps for TimeseriesHub {
    async fn append(
        &self,
        namespace: &str,
        container: &str,
        args: &str,
    ) -> Result<QueryResult, ExecError> {
        TimeseriesOps::append(self.engine(container)?.as_ref(), namespace, container, args).await
    }

    async fn downsample(
        &self,
        namespace: &str,
        container: &str,
        args: &str,
    ) -> Result<QueryResult, ExecError> {
        TimeseriesOps::downsample(self.engine(container)?.as_ref(), namespace, container, args).await
    }

    async fn retention_apply(
        &self,
        namespace: &str,
        container: &str,
        args: &str,
    ) -> Result<QueryResult, ExecError> {
        TimeseriesOps::retention_apply(self.engine(container)?.as_ref(), namespace, container, args)
            .await
    }

    async fn delete_series(
        &self,
        namespace: &str,
        container: &str,
        args: &str,
    ) -> Result<QueryResult, ExecError> {
        TimeseriesOps::delete_series(self.engine(container)?.as_ref(), namespace, container, args)
            .await
    }

    async fn clean_tombstones(
        &self,
        namespace: &str,
        container: &str,
        args: &str,
    ) -> Result<QueryResult, ExecError> {
        TimeseriesOps::clean_tombstones(self.engine(container)?.as_ref(), namespace, container, args)
            .await
    }

    async fn snapshot(
        &self,
        namespace: &str,
        container: &str,
        args: &str,
    ) -> Result<QueryResult, ExecError> {
        TimeseriesOps::snapshot(self.engine(container)?.as_ref(), namespace, container, args).await
    }
}

pub fn shared_vector_slot(
    slot: Arc<RwLock<Option<Arc<VectorEngine>>>>,
) -> SharedVectorCapability {
    Arc::new(SlotVectorCapability::new(slot))
}

pub fn shared_timeseries_hub(hub: TimeseriesHub) -> SharedTimeseriesOps {
    Arc::new(hub)
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_types::{ContainerSchema, Field, ValueDomain};
    use spacestorage_vector::{CollectionSpec, PointInput, StorageTier};
    use spacestorage_vector::model::named_vector::IndexKind;
    use spacestorage_types::{VectorDatatype, VectorMetric};

    fn ts_schema() -> ContainerSchema {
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

    #[tokio::test]
    async fn persistent_vector_engine_recovers_an_upsert_after_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let spec = CollectionSpec::new("demo", "embeddings")
            .with_vector(
                "dense",
                2,
                VectorMetric::Cosine,
                VectorDatatype::Float32,
                IndexKind::Plain,
            )
            .with_tier(StorageTier::Persistent);
        {
            let engine = VectorEngine::open_persistent_now(dir.path()).unwrap();
            engine.create_collection(spec.clone()).await.unwrap();
            engine
                .upsert_ordered(
                    "demo",
                    "embeddings",
                    vec![PointInput::new("p1", "dense", vec![1.0, 0.0])],
                    spacestorage_vector::WriteOrdering::Strong,
                )
                .await
                .unwrap();
            assert!(engine.is_persistent());
        }
        let recovered = VectorEngine::open_persistent_now(dir.path()).unwrap();
        let points = recovered
            .retrieve("demo", "embeddings", &["p1".to_string()])
            .unwrap();
        assert_eq!(points.len(), 1, "acked point survives reopen");
        assert_eq!(points[0].id, "p1");
    }

    #[tokio::test]
    async fn timeseries_hub_opens_a_catalog_container_and_refuses_an_unknown_one() {
        let dir = tempfile::tempdir().unwrap();
        let mut catalog = ContainerCatalog::complete_product();
        catalog
            .create(
                "demo",
                "metrics",
                L3Model::TimeSeries,
                false,
                Some(ts_schema()),
                StorageModeChoice::Persistent,
            )
            .unwrap();
        let hub = TimeseriesHub::new(
            EngineRegistry::new(),
            Arc::new(RwLock::new(catalog)),
            Some(dir.path().to_path_buf()),
        );
        assert_eq!(hub.reconcile().await.unwrap(), 1);
        assert!(hub.registry.get("metrics").is_some());
        let missing = hub
            .append("demo", "absent", r#"{"series":[]}"#)
            .await
            .unwrap_err();
        assert!(
            missing.to_string().contains("absent"),
            "unknown container must be a named refusal: {missing}"
        );
    }
}
