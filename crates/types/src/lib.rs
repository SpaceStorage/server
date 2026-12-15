//! L3 type catalog — first-binary creatable models (003 MVP slice).
//!
//! Complete-product surfaces also include L0 creatable workflows, L4 compositions,
//! and named CDC (intent 16 later-not-first).

pub mod ack;
pub mod canonical;
pub mod cassandra_inventory;
pub mod catalog;
pub mod cdc;
pub mod columnar_inventory;
pub mod composition;
pub mod cql;
pub mod decimal;
pub mod definition;
pub mod descriptor;
pub mod error;
pub mod ident;
pub mod idempotency;
pub mod l0;
pub mod schema;
pub mod search_inventory;
pub mod timeseries_inventory;
pub mod validate;
pub mod vector_inventory;
pub mod wide;

pub use ack::{AckKind, WriteAck};
pub use canonical::{
    CANONICAL_ENVELOPE_KEYS, CanonicalKind, VECTOR_CANONICAL_KINDS, vector_accepts_version,
    vector_canonical_kind,
};
pub use cassandra_inventory::{
    CASSANDRA_KEYSPACE_TYPE, CASSANDRA_TABLE_TYPE, cassandra_descriptors,
    cassandra_keyspace_descriptor, cassandra_table_descriptor,
};
pub use catalog::{
    Catalog, ContainerCatalog, DurableCreateHook, DurableDeleteHook, DurablePutHook,
    RowMaterialization, TypeCatalog, WriteInterceptorHook,
};
pub use cdc::{CdcCatalog, CdcEvent, CdcOp, CdcStream, CdcStreamSummary, CdcSyncRow};
pub use composition::{
    Composition, CompositionCatalog, CompositionKind, CompositionMember, CompositionSyncRow,
    L4_COMPOSITIONS, PlanetaryPlacement,
};
pub use cql::{
    BigInt, CqlDecimal, CqlDuration, CqlType, CqlTypeError, CqlValue, CqlValueError,
    civil_from_days, days_from_civil, format_date_days, format_duration, format_time_nanos,
    format_timestamp_millis, format_uuid, parse_date_days, parse_duration, parse_iso8601_millis,
    parse_time_nanos, parse_uuid, split_once_top_level, split_top_level,
};
pub use decimal::{DecimalValue, MAX_DECIMAL_PRECISION, compare_decimal_text};
pub use definition::{
    ContainerDefinition, ContainerDefinitionRecord, EncryptionAlgorithm, EncryptionDeclaration,
    EncryptionScope, StorageModeChoice,
};
pub use descriptor::{
    AnnDescriptor, CostClass, Kind, Level, OpKind, OperationSpec, Ordering, ProductVersion,
    TypeDescriptor, VECTOR_OPERATION_SPECS, VECTOR_OPERATIONS, vector_operation_spec,
};
pub use error::TypeError;
pub use ident::{ContainerId, ContainerName, NamespaceName, container_id_for, new_container_id};
pub use idempotency::{ExpectedVersion, IdempotencyToken, IdempotencyTokenError};
pub use l0::{
    HyperLogLog, L0_CREATABLE, L0_NOT_CREATABLE, L0Catalog, L0Container, L0ContainerSummary,
    L0CreateRequest, L0SyncRow, hll_hash64,
};
pub use schema::{
    AGGREGATE_STATE_CODEC_VERSION, AGGREGATE_STATE_FUNCTIONS, ContainerSchema,
    DEFAULT_DYNAMIC_MAX_TYPES, DEFAULT_JSON_MAX_DYNAMIC_DEPTH, DEFAULT_JSON_MAX_DYNAMIC_PATHS,
    DEFAULT_JSON_MAX_DYNAMIC_TYPES, DEFAULT_LOW_CARDINALITY_MAX_DICTIONARY, EnumEntry, EnumMapping,
    Field, FixedTimeZone, MAX_COMPOSITE_TYPE_DEPTH, MAX_VARIANT_TYPES, SIMPLE_AGGREGATE_FUNCTIONS,
    ScoreOrder, VECTOR_MAX_DIMS, VECTOR_MIN_DIMS, ValueDomain, VectorDatatype, VectorMetric,
    validate_vector_field,
};
pub use search_inventory::{
    DOCUMENT_INDEX_OPERATIONS, DOCUMENT_INDEX_TYPE, SEARCH_INDEX_OPERATIONS, SEARCH_INDEX_TYPE,
    document_index_descriptor, search_descriptors, search_index_descriptor,
};
pub use timeseries_inventory::{
    MERGETREE_TYPE, TIMESERIES_OPERATIONS, TIMESERIES_SEGMENT_OPERATIONS, TIMESERIES_SEGMENT_TYPE,
    TIMESERIES_TYPE, mergetree_descriptor, timeseries_descriptor, timeseries_descriptors,
    timeseries_segment_descriptor,
};
pub use validate::{
    refuse_inplace_codec_rewrite, refuse_inplace_key_rewrite, refuse_inplace_reencode_existing,
    validate_definition, validate_schema_alter,
};
pub use vector_inventory::{
    VECTOR_COLLECTION_TYPE, VECTOR_DATATYPES, VECTOR_METRICS, VECTOR_OPTIMIZER_KNOBS,
    VECTOR_PAYLOAD_INDEX_KINDS, VECTOR_QUANTIZATION_MODES, VECTOR_QUERY_OPERATIONS,
    VECTOR_SEARCH_TYPE, VectorRegistry,
};
pub use wide::{Int256, Uint256};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum L3Model {
    KvStore,
    RelationalTable,
    DocumentStore,
    /// Complete-product byte-object bucket (`019`). Not in the first-binary creatable set.
    ObjectCollection,
    /// Complete-product vector collection (`020`). L2 abstraction whose content
    /// model is the `vector_search` L3 storage model. Not first-binary.
    VectorCollection,
    /// Complete-product time-series model (`021`). One engine behind both the
    /// `timeseries` and `timeseries_segment` declared names. Not first-binary.
    TimeSeries,
    /// Complete-product search index (`023`). The metadata container is a
    /// `search_index` L3 StorageModel; documents live in the search engine's
    /// own WAL/segments, never in this container's rows. Not first-binary.
    SearchIndex,
    /// Complete-product Cassandra CQL table. The container carries the CQL
    /// schema in [`cql`]; partition data lives in the engine's SSTables.
    CassandraTable,
    /// Complete-product ClickHouse-compatible analytical table (`025`). Parts
    /// live in the columnar engine; not first-binary.
    ColumnarTable,
}

impl L3Model {
    pub fn machine_name(self) -> &'static str {
        match self {
            Self::KvStore => "kv_store",
            Self::RelationalTable => "relational_table",
            Self::DocumentStore => "document_store",
            Self::ObjectCollection => "object_collection",
            Self::VectorCollection => "vector_collection",
            Self::TimeSeries => "timeseries",
            Self::SearchIndex => "search_index",
            Self::CassandraTable => "cassandra_table",
            Self::ColumnarTable => "columnar_table",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::KvStore => "K/V Store",
            Self::RelationalTable => "Relational Table",
            Self::DocumentStore => "Document Store",
            Self::ObjectCollection => "Object Collection",
            Self::VectorCollection => "Vector Collection",
            Self::TimeSeries => "Time Series",
            Self::SearchIndex => "Search Index",
            Self::CassandraTable => "CQL Table",
            Self::ColumnarTable => "Columnar Table",
        }
    }

    pub fn schema_required(self) -> bool {
        matches!(
            self,
            Self::RelationalTable | Self::TimeSeries | Self::CassandraTable | Self::ColumnarTable
        )
    }

    /// FR-006: Relational Table / Document Store true; K/V Store false.
    pub fn snapshot_capable(self) -> bool {
        matches!(
            self,
            Self::RelationalTable
                | Self::DocumentStore
                | Self::TimeSeries
                | Self::SearchIndex
                | Self::CassandraTable
                | Self::ColumnarTable
        )
    }

    pub fn first_binary_creatable() -> &'static [L3Model] {
        &[Self::KvStore, Self::RelationalTable, Self::DocumentStore]
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "kv_store" | "K/V Store" | "kv_collection" => Some(Self::KvStore),
            "relational_table" | "Relational Table" => Some(Self::RelationalTable),
            "document_store" | "Document Store" => Some(Self::DocumentStore),
            "object_collection" | "Object Collection" => Some(Self::ObjectCollection),
            "vector_collection" | "Vector Collection" => Some(Self::VectorCollection),
            // One variant for the two declared time-series names (`021`
            // type-registration §2); the declared `type_name` stays on the
            // container, so the distinction is not lost.
            "timeseries" | "Time Series" | "timeseries_segment" | "Time Series Segment" => {
                Some(Self::TimeSeries)
            }
            "search_index" | "Search Index" => Some(Self::SearchIndex),
            "cassandra_table" | "CQL Table" => Some(Self::CassandraTable),
            "columnar_table" | "Columnar Table" => Some(Self::ColumnarTable),
            _ => None,
        }
    }

    /// Ordered / log-like types force multi_active off (FR-024b).
    pub fn multi_active_allowed(self) -> bool {
        // First-binary: all three refuse multi_active=on.
        false
    }
}

#[derive(Debug, Clone)]
pub struct Container {
    pub id: ContainerId,
    pub name: ContainerName,
    pub namespace: NamespaceName,
    pub model: L3Model,
    pub multi_active: bool,
    pub schema: Option<ContainerSchema>,
    pub mode: StorageModeChoice,
    pub encryption: Option<EncryptionDeclaration>,
    /// Source quorum domain carried by the committed definition (`030`).
    pub quorum_domain: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(model: L3Model, name: &str, schema: Option<ContainerSchema>) {
        let mut c = Catalog::new();
        let id = c
            .create(
                "default",
                name,
                model,
                false,
                schema,
                StorageModeChoice::Persistent,
            )
            .unwrap();
        let d = c.describe("default", name).unwrap();
        assert_eq!(d.id, id);
        assert_eq!(d.model, model);

        c.put(id, "k1", b"v1".to_vec()).unwrap();
        assert_eq!(c.get(id, "k1").unwrap(), Some(b"v1".as_slice()));
        assert!(c.delete_row(id, "k1").unwrap());
        assert_eq!(c.get(id, "k1").unwrap(), None);

        c.drop_container("default", name).unwrap();
        assert!(matches!(
            c.describe("default", name),
            Err(TypeError::NotFound)
        ));
    }

    #[test]
    fn create_describe_crud_drop_three_l3_models() {
        roundtrip(L3Model::KvStore, "kv", None);
        roundtrip(
            L3Model::RelationalTable,
            "rel",
            Some(ContainerSchema {
                fields: vec![Field {
                    name: "id".into(),
                    domain: ValueDomain::Uuid,
                    nullable: false,
                }],
            }),
        );
        roundtrip(L3Model::DocumentStore, "docs", None);
    }

    #[test]
    fn snapshot_capable_defaults() {
        assert!(L3Model::RelationalTable.snapshot_capable());
        assert!(L3Model::DocumentStore.snapshot_capable());
        assert!(!L3Model::KvStore.snapshot_capable());
        let d = TypeDescriptor::l3_model("kv_store", "K/V Store", false);
        assert!(!d.snapshot_capable);
        let r = TypeDescriptor::l3_model("relational_table", "Relational Table", true);
        assert!(r.snapshot_capable);
    }

    #[test]
    fn timeseries_model_parses_both_names_and_stays_out_of_first_binary() {
        // One variant for the two declared names (`021` type-registration §2).
        assert_eq!(L3Model::parse("timeseries"), Some(L3Model::TimeSeries));
        assert_eq!(
            L3Model::parse("timeseries_segment"),
            Some(L3Model::TimeSeries)
        );
        assert_eq!(L3Model::parse("Time Series"), Some(L3Model::TimeSeries));
        assert!(L3Model::TimeSeries.schema_required());
        assert!(L3Model::TimeSeries.snapshot_capable());
        assert!(!L3Model::TimeSeries.multi_active_allowed());
        // The first-binary creatable set is unchanged.
        assert_eq!(L3Model::first_binary_creatable().len(), 3);
        assert!(!L3Model::first_binary_creatable().contains(&L3Model::TimeSeries));
    }

    #[test]
    fn three_l3_creatable_and_multi_active_refused() {
        assert_eq!(L3Model::first_binary_creatable().len(), 3);
        let mut c = Catalog::default();
        c.create(
            "default",
            "kv",
            L3Model::KvStore,
            false,
            None,
            StorageModeChoice::Persistent,
        )
        .unwrap();
        let schema = ContainerSchema {
            fields: vec![Field {
                name: "id".into(),
                domain: ValueDomain::Uuid,
                nullable: false,
            }],
        };
        c.create(
            "default",
            "t",
            L3Model::RelationalTable,
            false,
            Some(schema),
            StorageModeChoice::Persistent,
        )
        .unwrap();
        c.create(
            "default",
            "docs",
            L3Model::DocumentStore,
            false,
            None,
            StorageModeChoice::Persistent,
        )
        .unwrap();
        assert!(matches!(
            c.create(
                "default",
                "x",
                L3Model::KvStore,
                true,
                None,
                StorageModeChoice::Persistent,
            ),
            Err(TypeError::MultiActiveUnsupported)
        ));
        assert!(matches!(
            c.create(
                "default",
                "bad",
                L3Model::RelationalTable,
                false,
                None,
                StorageModeChoice::Persistent,
            ),
            Err(TypeError::SchemaRequired)
        ));
    }

    /// T025: the additive L3 model round-trips through both spellings and stays
    /// out of the first-binary creatable set.
    #[test]
    fn columnar_l3_model_names_round_trip_and_is_not_first_binary() {
        let model = L3Model::ColumnarTable;
        assert_eq!(model.machine_name(), "columnar_table");
        assert_eq!(model.display_name(), "Columnar Table");
        assert_eq!(L3Model::parse("columnar_table"), Some(model));
        assert_eq!(L3Model::parse("Columnar Table"), Some(model));
        assert!(model.schema_required());
        assert!(model.snapshot_capable());
        assert!(!L3Model::first_binary_creatable().contains(&model));
        // Existing names still round-trip.
        assert_eq!(
            L3Model::parse(L3Model::RelationalTable.machine_name()),
            Some(L3Model::RelationalTable)
        );
    }
}
