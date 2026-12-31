//! Container / type catalogs with CRUD for first-binary L3 models.

use crate::definition::{ContainerDefinition, ContainerDefinitionRecord, StorageModeChoice};
use crate::descriptor::{ProductVersion, TypeDescriptor};
use crate::error::TypeError;
use crate::ident::{ContainerId, ContainerName, NamespaceName, container_id_for};
use crate::schema::ContainerSchema;
use crate::validate::{validate_definition, validate_schema_alter};
use crate::{Container, L3Model};
use spacestorage_compat::refuse_type_too_new;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug)]
pub struct TypeCatalog {
    types: HashMap<String, TypeDescriptor>,
}

impl Default for TypeCatalog {
    fn default() -> Self {
        Self::first_binary()
    }
}

impl TypeCatalog {
    pub fn empty() -> Self {
        Self {
            types: HashMap::new(),
        }
    }

    pub fn first_binary() -> Self {
        let mut t = Self::empty();
        for m in L3Model::first_binary_creatable() {
            t.types.insert(
                m.machine_name().into(),
                TypeDescriptor::l3_model(m.machine_name(), m.display_name(), m.schema_required()),
            );
        }
        t
    }

    /// Complete-product catalog: baseline ([`Self::complete_product_base`]) plus
    /// the 020 vector extension and the 021 time-series extension, both
    /// registered through the `003` extension path.
    pub fn complete_product() -> Self {
        let mut t = Self::complete_product_base();
        t.register_vector_extension();
        t.register_timeseries_extension();
        t.register_search_extension();
        t.register_cassandra_extension();
        t
    }

    /// The baseline catalog **before** any vector registration: first-binary L3 +
    /// creatable L0 + non-creatable L0 + L4 compositions + `object_collection`.
    /// The FR-154 baseline-preservation proof (020 T008/T150) is taken against
    /// this set, so registration is provably additive.
    pub fn complete_product_base() -> Self {
        let mut t = Self::first_binary();
        for name in crate::l0::L0_CREATABLE {
            if let Some(d) = crate::l0::l0_descriptor(name) {
                t.types.insert((*name).into(), d);
            }
        }
        for name in crate::l0::L0_NOT_CREATABLE {
            if let Some(d) = crate::l0::l0_descriptor(name) {
                t.types.insert((*name).into(), d);
            }
        }
        for name in crate::composition::L4_COMPOSITIONS {
            if let Some(d) = crate::composition::l4_descriptor(name) {
                t.types.insert((*name).into(), d);
            }
        }
        t.types.insert(
            "object_collection".into(),
            TypeDescriptor::l3_model("object_collection", "Object Collection", false),
        );
        t
    }

    /// Register the 020 vector extension (`003` FR-045–FR-049). Additive: inserts
    /// only the `vector_collection` (L2 Abstraction) and `vector_search` (L3
    /// StorageModel) descriptors; every pre-existing descriptor and the baseline
    /// type count are left unchanged (FR-154 / SC-008).
    pub fn register_vector_extension(&mut self) {
        self.types.insert(
            crate::vector_inventory::VECTOR_COLLECTION_TYPE.into(),
            crate::vector_inventory::vector_collection_descriptor(),
        );
        self.types.insert(
            crate::vector_inventory::VECTOR_SEARCH_TYPE.into(),
            crate::vector_inventory::vector_search_descriptor(),
        );
    }

    /// Register the 021 time-series extension (`003` FR-045–FR-049). Additive:
    /// inserts exactly `timeseries` (L3 StorageModel), `timeseries_segment` (L2
    /// Abstraction) and `mergetree` (L0 StorageLayout). No baseline descriptor
    /// and no baseline count changes (`021` FR-114 / SC-007).
    pub fn register_timeseries_extension(&mut self) {
        for descriptor in crate::timeseries_inventory::timeseries_descriptors() {
            self.types.insert(descriptor.name.clone(), descriptor);
        }
    }

    /// Register the 023 search extension (`003` FR-045–FR-049). Additive: inserts
    /// exactly `search_index` (L3 StorageModel) and `document_index` (L2
    /// Abstraction) with R13's op sets. No baseline descriptor and no baseline
    /// count changes (`023` FR-OS-002 / FR-OS-006).
    pub fn register_search_extension(&mut self) {
        for descriptor in crate::search_inventory::search_descriptors() {
            self.types.insert(descriptor.name.clone(), descriptor);
        }
    }

    /// Register the Cassandra CQL extension. Additive like the other three
    /// extensions: `cassandra_keyspace` (L2) and `cassandra_table` (L3) are
    /// inserted, no baseline descriptor is replaced.
    pub fn register_cassandra_extension(&mut self) {
        for descriptor in crate::cassandra_inventory::cassandra_descriptors() {
            self.types.insert(descriptor.name.clone(), descriptor);
        }
    }

    /// Register the `025` columnar extension. Additive: `columnar_table` (L3) is
    /// inserted and `mergetree` (L0) is reused, so a catalog that already carries
    /// the time-series extension gains no duplicate and the first-binary
    /// baseline is unchanged.
    pub fn register_columnar_extension(&mut self) {
        for descriptor in crate::columnar_inventory::columnar_descriptors() {
            self.types.insert(descriptor.name.clone(), descriptor);
        }
    }

    /// A catalog containing only the 023 search descriptors, for callers that
    /// need the extension surface without the baseline (`023` T008).
    pub fn search_registry() -> Self {
        let mut t = Self::empty();
        for descriptor in crate::search_inventory::search_descriptors() {
            t.types.insert(descriptor.name.clone(), descriptor);
        }
        t
    }

    /// Number of registered type descriptors (baseline count + any extensions).
    pub fn len(&self) -> usize {
        self.types.len()
    }

    pub fn is_empty(&self) -> bool {
        self.types.is_empty()
    }

    /// Sorted list of registered type names (stable for baseline snapshots).
    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.types.keys().cloned().collect();
        names.sort();
        names
    }

    /// The vector extension's registered inventory (answered from metadata, no
    /// data read; FR-006/FR-011).
    pub fn vector_registry() -> crate::vector_inventory::VectorRegistry {
        crate::vector_inventory::VectorRegistry::canonical()
    }

    pub fn get(&self, name: &str) -> Option<&TypeDescriptor> {
        self.types.get(name)
    }

    /// Resolve machine or display name against registered descriptors.
    pub fn resolve(&self, name: &str) -> Option<&TypeDescriptor> {
        if let Some(d) = self.types.get(name) {
            return Some(d);
        }
        let model = L3Model::parse(name)?;
        self.types.get(model.machine_name())
    }

    pub fn describe(&self, name: &str) -> Result<&TypeDescriptor, TypeError> {
        self.resolve(name).ok_or(TypeError::UnknownType)
    }

    /// Register or replace a descriptor (admin / tests).
    pub fn register_descriptor(&mut self, descriptor: TypeDescriptor) {
        self.types.insert(descriptor.name.clone(), descriptor);
    }
}

pub type Catalog = ContainerCatalog;

pub struct ContainerCatalog {
    pub types: TypeCatalog,
    /// Local cluster product version for rolling-upgrade refuse (015).
    product_version: ProductVersion,
    containers: BTreeMap<(String, String), Container>,
    /// In-memory row store for CRUD smoke (canonical blob path readiness).
    ///
    /// From `030` phase 1 this is a **projection**: a production row write is
    /// committed through `CommitService` and installed with
    /// [`Self::put_committed`], never acknowledged from inside the lock.
    rows: HashMap<ContainerId, BTreeMap<String, Vec<u8>>>,
    /// A production process (`030` FR-003): every synchronous row mutation is
    /// refused with [`TypeError::CommitRequiresAsync`]. `false` in
    /// [`Self::new`] so unit tests keep the synchronous path; the daemon sets
    /// it from its own configuration.
    production: bool,
    /// Process-local count of refused synchronous row writes (`030` FR-023).
    /// Feeds `spacestorage_catalog_put_uncommitted_total`; deliberately carries
    /// no registry or metrics dependency so `types` stays leaf-level.
    uncommitted_puts: AtomicU64,
    /// Optional durable put (WAL) after memory insert — Persistent/Hybrid only.
    /// A production catalog installs none (`030` T015): a committed row is
    /// already durable and a synchronous put is refused.
    durable_put: Option<DurablePutHook>,
    /// Optional durable delete (WAL) before the in-memory row is removed.
    /// A production catalog installs none (`030` T015).
    durable_delete: Option<DurableDeleteHook>,
    /// Optional durable create (catalog definitions.jsonl). This hook stays: a
    /// container definition is a fast-start cache, not a client row write.
    durable_create: Option<DurableCreateHook>,
    /// Optional 010 dual-write interceptor on the coordinating write path.
    write_interceptor: Option<WriteInterceptorHook>,
}

/// How a row map reached [`ContainerCatalog::replace_rows`] (`030` FR-019).
///
/// The marker exists so a production caller is visible at the call site: the
/// only legitimate users are pre-`Ready` hydration and local replay of content
/// that is already durable. Neither acknowledges a write, and neither is a
/// client request path.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowMaterialization {
    /// Pre-`Ready` WAL content hydrate (`lifecycle::restore_storage`).
    Hydration,
    /// Local replay of already-durable content (job-driver materialization).
    Replay,
}

/// Sync hook invoked after an in-memory put for durable modes (013 residual).
pub type DurablePutHook =
    Arc<dyn Fn(ContainerId, StorageModeChoice, &str, &[u8]) -> Result<(), String> + Send + Sync>;

/// Sync hook invoked before an in-memory delete for durable modes (`026`).
pub type DurableDeleteHook = Arc<dyn Fn(ContainerId, &str) -> Result<(), String> + Send + Sync>;

/// Sync hook invoked after container create for Persistent/Hybrid (definitions persist).
///
/// `030` T040: the cache is written from the full committed record, never from a
/// local-only shape, so a line in `definitions.jsonl` carries everything the
/// committed definition carried.
pub type DurableCreateHook =
    Arc<dyn Fn(&ContainerDefinitionRecord) -> Result<(), String> + Send + Sync>;

/// Coordinating write-path interceptor (010 dual-write). Called after the local row is
/// staged with `&mut Catalog` so the hook can mirror onto the target without re-locking;
/// `Err` rolls the source put back so the client is not acked.
pub type WriteInterceptorHook = Arc<
    dyn Fn(&mut ContainerCatalog, ContainerId, &str, &[u8]) -> Result<(), String> + Send + Sync,
>;

impl Default for ContainerCatalog {
    fn default() -> Self {
        Self::new()
    }
}

impl ContainerCatalog {
    pub fn new() -> Self {
        Self {
            types: TypeCatalog::first_binary(),
            product_version: ProductVersion::FIRST_BINARY,
            containers: BTreeMap::new(),
            rows: HashMap::new(),
            production: false,
            uncommitted_puts: AtomicU64::new(0),
            durable_put: None,
            durable_delete: None,
            durable_create: None,
            write_interceptor: None,
        }
    }

    /// Mark this catalog as belonging to a production process (`030` FR-003).
    ///
    /// A production catalog refuses `put`, `put_mirrored` and `delete_row` with
    /// [`TypeError::CommitRequiresAsync`] and counts each refusal. There is no
    /// config key and no build feature that turns the refusal off; the daemon
    /// decides the value once, when it builds the catalog.
    pub fn set_production(&mut self, production: bool) {
        self.production = production;
    }

    /// Builder form of [`Self::set_production`].
    pub fn with_production(mut self, production: bool) -> Self {
        self.set_production(production);
        self
    }

    /// Whether this is a production catalog (`030` FR-003).
    pub fn is_production(&self) -> bool {
        self.production
    }

    /// Number of synchronous row writes refused because this is a production
    /// catalog (`030` FR-023). The daemon exposes it as
    /// `spacestorage_catalog_put_uncommitted_total`; the anti-regression gate of
    /// phase 10 asserts it stays zero on a commit-converted path.
    pub fn uncommitted_put_count(&self) -> u64 {
        self.uncommitted_puts.load(Ordering::Relaxed)
    }

    /// Whether a synchronous durable put hook is installed. A production
    /// catalog installs none (`030` T015), and the daemon path asserts that.
    pub fn has_durable_put_hook(&self) -> bool {
        self.durable_put.is_some()
    }

    /// Whether a synchronous durable delete hook is installed (`030` T015).
    pub fn has_durable_delete_hook(&self) -> bool {
        self.durable_delete.is_some()
    }

    /// Count one refused synchronous row write at the refusal site, so a caller
    /// that discards the `Err` is still counted (`030` T014).
    fn note_uncommitted_put(&self) {
        self.uncommitted_puts.fetch_add(1, Ordering::Relaxed);
    }

    /// The production refusal (`030` FR-003). Unconditional at runtime: it runs
    /// before any state change, so a refused call leaves `rows` untouched.
    fn refuse_uncommitted(&self) -> Result<(), TypeError> {
        if self.production {
            self.note_uncommitted_put();
            return Err(TypeError::CommitRequiresAsync);
        }
        Ok(())
    }

    /// Register the `025` columnar extension on this catalog's type set.
    /// Additive: `columnar_table` (L3) is inserted and `mergetree` (L0) reused.
    pub fn register_columnar_extension(&mut self) {
        self.types.register_columnar_extension();
    }

    /// A complete-product node: the extended type catalog plus the matching
    /// product version, so the version gate accepts the 021 descriptors while
    /// [`Self::new`] (first binary) still refuses them.
    pub fn complete_product() -> Self {
        let mut catalog = Self::new();
        catalog.types = TypeCatalog::complete_product();
        catalog.product_version = ProductVersion::COMPLETE_PRODUCT;
        catalog
    }

    pub fn product_version(&self) -> ProductVersion {
        self.product_version
    }
    pub fn set_product_version(&mut self, version: ProductVersion) {
        self.product_version = version;
    }

    /// Install the optional durable hooks. The daemon installs no row hook on a
    /// production catalog (`030` T015): `put`/`put_mirrored`/`delete_row` refuse
    /// there instead of falling back to a local fsync, so a missing hook is
    /// loud rather than silent.
    pub fn set_durable_hooks(
        &mut self,
        put: Option<DurablePutHook>,
        create: Option<DurableCreateHook>,
    ) {
        self.durable_put = put;
        self.durable_create = create;
    }

    /// Install the durable-delete hook (`026` T018). Kept separate from
    /// [`Self::set_durable_hooks`] so existing callers keep their signature.
    pub fn set_durable_delete_hook(&mut self, hook: Option<DurableDeleteHook>) {
        self.durable_delete = hook;
    }

    pub fn set_write_interceptor(&mut self, hook: Option<WriteInterceptorHook>) {
        self.write_interceptor = hook;
    }

    /// Create via `validate_definition` + `TypeCatalog` lookup (FR-016).
    pub fn create(
        &mut self,
        namespace: impl Into<String>,
        name: impl Into<String>,
        model: L3Model,
        multi_active: bool,
        schema: Option<ContainerSchema>,
        mode: StorageModeChoice,
    ) -> Result<ContainerId, TypeError> {
        let def = ContainerDefinition {
            type_name: model.machine_name().into(),
            mode,
            multi_active,
            schema: schema.clone(),
            encryption: None,
        };
        self.create_from_definition(namespace, name, &def)
    }

    pub fn create_from_definition(
        &mut self,
        namespace: impl Into<String>,
        name: impl Into<String>,
        def: &ContainerDefinition,
    ) -> Result<ContainerId, TypeError> {
        if matches!(def.mode, StorageModeChoice::Memory) {
            if let Some(enc) = &def.encryption {
                if matches!(enc.scope, crate::definition::EncryptionScope::Drives) {
                    return Err(TypeError::Msg(
                        "EncryptionScopeInvalid{mode=memory, scope=drives}".into(),
                    ));
                }
            }
        }
        let model = validate_definition(&self.types, def)?;
        let descriptor = self.types.describe(&def.type_name)?;
        refuse_type_too_new(
            self.product_version,
            &descriptor.name,
            descriptor.introduced_in,
        )
        .map_err(|e| TypeError::Msg(e.to_string()))?;
        let ns = namespace.into();
        let n = name.into();
        let key = (ns.clone(), n.clone());
        if self.containers.contains_key(&key) {
            return Err(TypeError::AlreadyExists);
        }
        // Same (namespace, name) → same id on every node so replication and
        // quorum reads agree without a prior Raft container create.
        let id = container_id_for(&ns, &n);
        let c = Container {
            id,
            name: ContainerName::new(n.clone()),
            namespace: NamespaceName::new(ns.clone()),
            model,
            multi_active: false,
            schema: def.schema.clone(),
            mode: def.mode,
            encryption: def.encryption.clone(),
            quorum_domain: "default".into(),
        };
        // Preserve rows a peer already applied under this id before local create.
        self.rows.entry(id).or_default();
        self.containers.insert(key, c);
        if !matches!(def.mode, StorageModeChoice::Memory) {
            if let Some(hook) = &self.durable_create {
                let record = ContainerDefinitionRecord::new(
                    ns.clone(),
                    n.clone(),
                    id,
                    def.clone(),
                    "default",
                );
                hook(&record).map_err(|e| TypeError::Msg(e))?;
            }
        }
        Ok(id)
    }

    /// Install a committed container definition as the local catalog projection.
    ///
    /// `030` T040/T043: this is the production create path and the local
    /// projection path. The record comes from committed cluster metadata, is
    /// idempotent on its derived id, and writes the `definitions.jsonl` fast-start
    /// cache through [`Self::durable_create`]. A definition that exists only in
    /// the cache never reaches this method and therefore never creates a
    /// container (FR-012).
    pub fn install_committed(
        &mut self,
        record: &ContainerDefinitionRecord,
    ) -> Result<ContainerId, TypeError> {
        let expected = container_id_for(&record.namespace, &record.name);
        if record.container_id != expected {
            return Err(TypeError::Msg("container_id_mismatch".into()));
        }
        if matches!(record.mode(), StorageModeChoice::Memory) {
            if let Some(enc) = record.encryption() {
                if matches!(enc.scope, crate::definition::EncryptionScope::Drives) {
                    return Err(TypeError::Msg(
                        "EncryptionScopeInvalid{mode=memory, scope=drives}".into(),
                    ));
                }
            }
        }
        let model = record.model().ok_or(TypeError::UnknownType)?;
        let key = (record.namespace.clone(), record.name.clone());
        if let Some(existing) = self.containers.get(&key) {
            if existing.id != record.container_id {
                return Err(TypeError::AlreadyExists);
            }
            let unchanged = existing.model == model
                && existing.multi_active == record.definition.multi_active
                && existing.schema == record.definition.schema
                && existing.mode == record.definition.mode
                && existing.encryption == record.definition.encryption
                && existing.quorum_domain == record.quorum_domain;
            if unchanged {
                return Ok(record.container_id);
            }
        }
        let c = Container {
            id: record.container_id,
            name: ContainerName::new(record.name.clone()),
            namespace: NamespaceName::new(record.namespace.clone()),
            model,
            multi_active: record.definition.multi_active,
            schema: record.definition.schema.clone(),
            mode: record.definition.mode,
            encryption: record.definition.encryption.clone(),
            quorum_domain: record.quorum_domain.clone(),
        };
        self.rows.entry(record.container_id).or_default();
        self.containers.insert(key, c);
        if !matches!(record.mode(), StorageModeChoice::Memory) {
            if let Some(hook) = &self.durable_create {
                hook(record).map_err(|e| TypeError::Msg(e))?;
            }
        }
        Ok(record.container_id)
    }

    /// Restore a committed definition without writing the cache hook (boot
    /// projection from applied cluster state). Idempotent on the derived id.
    pub fn restore_committed(
        &mut self,
        record: &ContainerDefinitionRecord,
    ) -> Result<ContainerId, TypeError> {
        let hook = self.durable_create.take();
        let result = self.install_committed(record);
        self.durable_create = hook;
        result
    }

    /// Restore a container with a known id (boot from definitions.jsonl).
    pub fn restore_container(
        &mut self,
        id: ContainerId,
        namespace: impl Into<String>,
        name: impl Into<String>,
        model: L3Model,
        mode: StorageModeChoice,
        schema: Option<ContainerSchema>,
    ) -> Result<(), TypeError> {
        let ns = namespace.into();
        let n = name.into();
        let key = (ns.clone(), n.clone());
        if let Some(existing) = self.containers.get(&key) {
            if existing.id == id {
                return Ok(());
            }
            return Err(TypeError::AlreadyExists);
        }
        let c = Container {
            id,
            name: ContainerName::new(n),
            namespace: NamespaceName::new(ns),
            model,
            multi_active: false,
            schema,
            mode,
            encryption: None,
            quorum_domain: "default".into(),
        };
        self.rows.entry(id).or_default();
        self.containers.insert(key, c);
        Ok(())
    }

    /// Replace in-memory rows for a container (WAL content hydrate / replay).
    ///
    /// **Non-acknowledging.** It installs a projection that is already durable
    /// and never acknowledges a write, so it is not a client request path: a
    /// client row write goes through [`Self::put_committed`] after a commit.
    /// The [`RowMaterialization`] marker makes every caller state which path it
    /// is, so a new production caller is visible in review (`030` FR-019).
    ///
    /// ```compile_fail
    /// # use spacestorage_types::{ContainerCatalog, container_id_for};
    /// # use std::collections::{BTreeMap, HashMap};
    /// let mut cat = ContainerCatalog::new();
    /// let id = container_id_for("ns", "kv");
    /// // Refused at compile time: no `RowMaterialization` marker.
    /// let _ = cat.replace_rows(id, HashMap::new());
    /// ```
    #[doc(hidden)]
    pub fn replace_rows(
        &mut self,
        id: ContainerId,
        rows: HashMap<String, Vec<u8>>,
        materialization: RowMaterialization,
    ) -> Result<(), TypeError> {
        // The marker is a review gate, not a behaviour switch: hydration and
        // replay install the projection verbatim.
        match materialization {
            RowMaterialization::Hydration | RowMaterialization::Replay => {}
        }
        if !self.rows.contains_key(&id) {
            return Err(TypeError::NotFound);
        }
        self.rows.insert(id, rows.into_iter().collect());
        Ok(())
    }

    /// First-binary alter: type fixed for life; additive schema / mode updates (FR-017b).
    pub fn alter(
        &mut self,
        namespace: &str,
        name: &str,
        new_type: Option<&str>,
        schema: Option<ContainerSchema>,
        mode: Option<StorageModeChoice>,
    ) -> Result<(), TypeError> {
        let key = (namespace.into(), name.into());
        let (id, prev_mode, prev_schema, prev_model) = {
            let c = self.containers.get(&key).ok_or(TypeError::NotFound)?;
            (c.id, c.mode, c.schema.clone(), c.model)
        };

        if let Some(tn) = new_type {
            let requested = self
                .types
                .resolve(tn)
                .and_then(|d| L3Model::parse(&d.name))
                .or_else(|| L3Model::parse(tn));
            if requested.map(|m| m != prev_model).unwrap_or(true) {
                return Err(TypeError::TypeImmutable);
            }
        }

        if let Some(ref next_schema) = schema {
            validate_schema_alter(prev_schema.as_ref(), next_schema)?;
        }

        if let Some(m) = mode {
            if m != prev_mode {
                let has_rows = self.rows.get(&id).map(|r| !r.is_empty()).unwrap_or(false);
                if has_rows {
                    // Mode flip on existing rows = in-place codec/storage rewrite (FR-004).
                    return Err(crate::validate::refuse_inplace_codec_rewrite());
                }
            }
        }

        let c = self.containers.get_mut(&key).ok_or(TypeError::NotFound)?;
        if let Some(next_schema) = schema {
            c.schema = Some(next_schema);
        }
        if let Some(m) = mode {
            c.mode = m;
        }

        Ok(())
    }

    /// Explicit refuse for in-place key rewrite of existing data (FR-004 / 010).
    pub fn refuse_inplace_key_change(&self) -> TypeError {
        crate::validate::refuse_inplace_key_rewrite()
    }

    pub fn describe(&self, namespace: &str, name: &str) -> Result<&Container, TypeError> {
        self.containers
            .get(&(namespace.into(), name.into()))
            .ok_or(TypeError::NotFound)
    }

    pub fn drop_container(&mut self, namespace: &str, name: &str) -> Result<(), TypeError> {
        let key = (namespace.into(), name.into());
        let c = self.containers.remove(&key).ok_or(TypeError::NotFound)?;
        self.rows.remove(&c.id);
        Ok(())
    }

    /// Remove a public name binding without deleting the container's rows (010 T078 retain_source).
    pub fn unbind_name(&mut self, namespace: &str, name: &str) -> Result<ContainerId, TypeError> {
        let key = (namespace.into(), name.into());
        let c = self.containers.remove(&key).ok_or(TypeError::NotFound)?;
        Ok(c.id)
    }

    /// Rebind a container to a new public name in the same namespace; rows stay on the id.
    pub fn rename_container(
        &mut self,
        namespace: &str,
        from: &str,
        to: &str,
    ) -> Result<(), TypeError> {
        let from_key = (namespace.into(), from.into());
        let to_key = (namespace.into(), to.into());
        if self.containers.contains_key(&to_key) {
            return Err(TypeError::AlreadyExists);
        }
        let mut c = self
            .containers
            .remove(&from_key)
            .ok_or(TypeError::NotFound)?;
        c.name = ContainerName::new(to);
        self.containers.insert(to_key, c);
        Ok(())
    }

    /// Synchronous row insert. In a production catalog this refuses with
    /// [`TypeError::CommitRequiresAsync`] and counts the refusal (`030`
    /// FR-003/FR-023); the only production insert is [`Self::put_committed`].
    pub fn put(&mut self, id: ContainerId, key: &str, value: Vec<u8>) -> Result<(), TypeError> {
        self.refuse_uncommitted()?;
        let mode = self
            .containers
            .values()
            .find(|c| c.id == id)
            .map(|c| c.mode)
            .ok_or(TypeError::NotFound)?;
        if !self.rows.contains_key(&id) {
            return Err(TypeError::NotFound);
        }
        let prev = self.rows.get(&id).and_then(|m| m.get(key).cloned());
        if !matches!(mode, StorageModeChoice::Memory) {
            if let Some(hook) = &self.durable_put {
                hook(id, mode, key, &value).map_err(TypeError::Msg)?;
            }
        }
        let map = self.rows.get_mut(&id).ok_or(TypeError::NotFound)?;
        map.insert(key.into(), value.clone());
        // Dual-write: counted source ack waits for mapped target apply (010 R4).
        // Temporarily take the hook so it can call `put_mirrored` on `&mut self`.
        let hook = self.write_interceptor.take();
        let intercept = match &hook {
            Some(h) => h(self, id, key, &value),
            None => Ok(()),
        };
        self.write_interceptor = hook;
        if let Err(e) = intercept {
            let map = self.rows.get_mut(&id).ok_or(TypeError::NotFound)?;
            match prev {
                Some(old) => {
                    map.insert(key.into(), old);
                }
                None => {
                    map.remove(key);
                }
            }
            return Err(TypeError::Msg(e));
        }
        Ok(())
    }

    /// Apply a mirrored dual-write put without re-entering the write interceptor.
    /// Runs the durable put hook (WAL / write-quorum wait) for Persistent/Hybrid
    /// in a non-production catalog; a production catalog refuses, because the
    /// durable decision belongs to the commit path (`030` FR-003).
    pub fn put_mirrored(
        &mut self,
        id: ContainerId,
        key: &str,
        value: Vec<u8>,
    ) -> Result<(), TypeError> {
        self.refuse_uncommitted()?;
        let mode = self
            .containers
            .values()
            .find(|c| c.id == id)
            .map(|c| c.mode)
            .ok_or(TypeError::NotFound)?;
        if !self.rows.contains_key(&id) {
            return Err(TypeError::NotFound);
        }
        if !matches!(mode, StorageModeChoice::Memory) {
            if let Some(hook) = &self.durable_put {
                hook(id, mode, key, &value).map_err(TypeError::Msg)?;
            }
        }
        let map = self.rows.get_mut(&id).ok_or(TypeError::NotFound)?;
        map.insert(key.into(), value);
        Ok(())
    }

    /// The only production row insert (`030` FR-002).
    ///
    /// The commit has already returned `Ok`, so this writes the projection and
    /// nothing else: no durable hook, no fsync, no acknowledgement. It never
    /// takes a `&Committed` because `spacestorage-types` must not name a type
    /// from `spacestorage-commit` (that would close a `types -> commit -> types`
    /// cycle), which is why it takes primitives.
    ///
    /// `key` is the byte key the version log indexes by; the projection keeps
    /// `String` keys, so the conversion happens here (lossy exactly where it
    /// already is). `tombstone = true` removes the projected row.
    pub fn put_committed(
        &mut self,
        container_id: ContainerId,
        key: &[u8],
        encoded_value: &[u8],
        tombstone: bool,
    ) -> Result<(), TypeError> {
        if !self.rows.contains_key(&container_id) {
            return Err(TypeError::NotFound);
        }
        let key = String::from_utf8_lossy(key).into_owned();
        let map = self
            .rows
            .get_mut(&container_id)
            .ok_or(TypeError::NotFound)?;
        if tombstone {
            map.remove(&key);
        } else {
            map.insert(key, encoded_value.to_vec());
        }
        Ok(())
    }

    /// Install a row that a replication apply already fsynced. Does not run the
    /// durable hook (that hook must not dial peers, and the WAL append already
    /// happened on the blocking pool). Creates the row map when a peer applied
    /// before this node created the container metadata.
    ///
    /// **Replica-apply only** (`030` plan §"The catalog becomes a projection"):
    /// called from `apply_on_node` with `update_catalog = true` and from
    /// `quorum::note_catalog`. It is not reachable from a client request and is
    /// never refused: a replica apply is not a client write.
    pub fn put_applied(&mut self, id: ContainerId, key: &str, value: Vec<u8>) -> bool {
        self.rows.entry(id).or_default().insert(key.into(), value);
        true
    }

    /// Boot-time projection of a version-log or WAL row into the local catalog.
    pub fn project_hydrated_row(
        &mut self,
        id: ContainerId,
        key: &[u8],
        value: &[u8],
    ) -> Result<(), TypeError> {
        if !self.containers.values().any(|c| c.id == id) {
            return Err(TypeError::NotFound);
        }
        let key = String::from_utf8_lossy(key).into_owned();
        self.rows.entry(id).or_default().insert(key, value.to_vec());
        Ok(())
    }

    /// Remove a row after a replicated tombstone has been fsynced.
    ///
    /// **Replica-apply only**, same contract as [`Self::put_applied`].
    pub fn delete_applied(&mut self, id: ContainerId, key: &str) -> bool {
        let Some(map) = self.rows.get_mut(&id) else {
            return false;
        };
        map.remove(key).is_some()
    }

    pub fn get(&self, id: ContainerId, key: &str) -> Result<Option<&[u8]>, TypeError> {
        let map = self.rows.get(&id).ok_or(TypeError::NotFound)?;
        Ok(map.get(key).map(|v| v.as_slice()))
    }

    /// Delete a row. For Persistent/Hybrid containers the durable delete hook
    /// (WAL append + fsync) runs **before** the in-memory map removal, so a
    /// failed fsync leaves the row visible and the client is not acked
    /// (data-model §3 Durability). Memory mode is a plain map remove.
    ///
    /// In a production catalog the call refuses with
    /// [`TypeError::CommitRequiresAsync`] and is counted: a delete is a commit
    /// (`Mutation::Delete`), not a local unlink (`030` FR-003).
    pub fn delete_row(&mut self, id: ContainerId, key: &str) -> Result<bool, TypeError> {
        self.refuse_uncommitted()?;
        let mode = self
            .containers
            .values()
            .find(|c| c.id == id)
            .map(|c| c.mode)
            .ok_or(TypeError::NotFound)?;
        let map = self.rows.get(&id).ok_or(TypeError::NotFound)?;
        if !map.contains_key(key) {
            return Ok(false);
        }
        if !matches!(mode, StorageModeChoice::Memory) {
            if let Some(hook) = &self.durable_delete {
                hook(id, key).map_err(TypeError::Msg)?;
            }
        }
        let map = self.rows.get_mut(&id).ok_or(TypeError::NotFound)?;
        Ok(map.remove(key).is_some())
    }

    pub fn exists(&self, id: ContainerId, key: &str) -> Result<bool, TypeError> {
        let map = self.rows.get(&id).ok_or(TypeError::NotFound)?;
        Ok(map.contains_key(key))
    }

    /// Sorted key listing for SCAN/EXISTS helpers.
    pub fn keys(&self, id: ContainerId) -> Result<Vec<String>, TypeError> {
        let map = self.rows.get(&id).ok_or(TypeError::NotFound)?;
        Ok(map.keys().cloned().collect())
    }

    /// Return up to `limit` keys strictly after `after` in sorted order, without
    /// cloning the full key set (`INV-006`).
    ///
    /// The returned marker is the **last returned key** when more matching keys
    /// exist (pass it as the next `after`), and `None` when the range is
    /// exhausted. It is a continuation cursor, never the first unreturned key.
    pub fn keys_page(
        &self,
        id: ContainerId,
        after: Option<&str>,
        limit: usize,
        match_pat: Option<&str>,
    ) -> Result<(Vec<String>, Option<String>), TypeError> {
        let map = self.rows.get(&id).ok_or(TypeError::NotFound)?;
        let limit = limit.max(1);
        let mut out = Vec::new();
        let mut last: Option<String> = None;
        let mut iter: Box<dyn Iterator<Item = (&String, &Vec<u8>)> + '_> = match after {
            Some(marker) => Box::new(map.range::<str, _>((
                std::ops::Bound::Excluded(marker),
                std::ops::Bound::Unbounded,
            ))),
            None => Box::new(map.iter()),
        };
        for (key, _) in iter.by_ref() {
            if match_pat.is_some_and(|pat| !glob_match(pat, key)) {
                continue;
            }
            if out.len() == limit {
                return Ok((out, last));
            }
            last = Some(key.clone());
            out.push(key.clone());
        }
        Ok((out, None))
    }

    /// Return up to `limit` keys strictly before `before` in descending sorted
    /// order (`INV-006`), mirroring [`Self::keys_page`].
    pub fn keys_page_desc(
        &self,
        id: ContainerId,
        before: Option<&str>,
        limit: usize,
        match_pat: Option<&str>,
    ) -> Result<(Vec<String>, Option<String>), TypeError> {
        let map = self.rows.get(&id).ok_or(TypeError::NotFound)?;
        let limit = limit.max(1);
        let mut out = Vec::new();
        let mut last: Option<String> = None;
        let mut iter: Box<dyn Iterator<Item = &String>> = match before {
            Some(marker) => Box::new(
                map.range::<str, _>((
                    std::ops::Bound::Unbounded,
                    std::ops::Bound::Excluded(marker),
                ))
                .rev()
                .map(|(key, _)| key),
            ),
            None => Box::new(map.keys().rev()),
        };
        for key in iter.by_ref() {
            if match_pat.is_some_and(|pat| !glob_match(pat, key)) {
                continue;
            }
            if out.len() == limit {
                return Ok((out, last));
            }
            last = Some(key.clone());
            out.push(key.clone());
        }
        Ok((out, None))
    }

    /// Cursor-based SCAN over container keys. `match_pat` supports `*` wildcards.
    pub fn scan(
        &self,
        id: ContainerId,
        cursor: u64,
        count: usize,
        match_pat: Option<&str>,
    ) -> Result<(u64, Vec<String>), TypeError> {
        let map = self.rows.get(&id).ok_or(TypeError::NotFound)?;
        let count = count.max(1);
        let mut matched_index = 0u64;
        let start = cursor;
        let mut out = Vec::new();
        let mut next = 0u64;
        for key in map.keys() {
            if !match_pat.map(|p| glob_match(p, key)).unwrap_or(true) {
                continue;
            }
            if matched_index >= start && out.len() < count {
                out.push(key.clone());
            }
            matched_index += 1;
            if matched_index > start + count as u64 {
                next = matched_index.saturating_sub(1);
                break;
            }
        }
        if out.len() < count {
            next = 0;
        }
        Ok((next, out))
    }

    /// Page container descriptors in one namespace (`INV-005`).
    pub fn containers_in_namespace_page(
        &self,
        namespace: &str,
        after: Option<&str>,
        limit: usize,
    ) -> (Vec<Container>, Option<String>, bool) {
        let limit = limit.max(1);
        let start = match after {
            Some(marker) => std::ops::Bound::Excluded((namespace.to_string(), marker.to_string())),
            None => std::ops::Bound::Included((namespace.to_string(), String::new())),
        };
        let mut page = Vec::new();
        let mut has_more = false;
        for ((ns, _), c) in self
            .containers
            .range((start, std::ops::Bound::Unbounded))
        {
            if ns != namespace {
                break;
            }
            if page.len() == limit {
                has_more = true;
                break;
            }
            page.push(c.clone());
        }
        let next = if has_more {
            page.last().map(|c| c.name.as_str().to_string())
        } else {
            None
        };
        (page, next, has_more)
    }

    /// Logical byte/object counts for quota seeding (RF does not multiply).
    pub fn logical_usage(&self, id: ContainerId) -> (u64, u64) {
        self.rows
            .get(&id)
            .map(|rows| {
                (
                    rows.values().map(|v| v.len() as u64).sum(),
                    rows.len() as u64,
                )
            })
            .unwrap_or((0, 0))
    }

    pub fn list(&self) -> impl Iterator<Item = &Container> {
        self.containers.values()
    }
}

fn glob_match(pat: &str, key: &str) -> bool {
    if !pat.contains('*') && !pat.contains('?') {
        return pat == key;
    }
    let mut pi = 0;
    let mut ki = 0;
    let pb = pat.as_bytes();
    let kb = key.as_bytes();
    let mut star_p = None;
    let mut star_k = None;
    while ki < kb.len() {
        if pi < pb.len() && (pb[pi] == b'?' || pb[pi] == kb[ki]) {
            pi += 1;
            ki += 1;
        } else if pi < pb.len() && pb[pi] == b'*' {
            star_p = Some(pi);
            star_k = Some(ki);
            pi += 1;
        } else if let (Some(sp), Some(sk)) = (star_p, star_k) {
            pi = sp + 1;
            ki = sk + 1;
            star_k = Some(ki);
        } else {
            return false;
        }
    }
    while pi < pb.len() && pb[pi] == b'*' {
        pi += 1;
    }
    pi == pb.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{Field, ValueDomain};
    use uuid::Uuid;

    /// T006 (`023` FR-OS-002/FR-OS-006): search registration is additive over the
    /// `020`/`021` baseline.
    #[test]
    fn search_registration_is_additive_over_the_baseline() {
        let base = TypeCatalog::complete_product_base();
        let base_count = base.len();
        let snapshot: Vec<(String, String)> = base
            .names()
            .into_iter()
            .map(|name| {
                let descriptor = base.get(&name).expect("baseline descriptor");
                (name, format!("{descriptor:?}"))
            })
            .collect();

        let mut extended = TypeCatalog::complete_product_base();
        extended.register_search_extension();
        assert_eq!(extended.len(), base_count + 2);

        for (name, before) in &snapshot {
            let after = extended.get(name).expect("baseline descriptor survives");
            assert_eq!(
                &format!("{after:?}"),
                before,
                "baseline descriptor {name} changed after search registration"
            );
        }

        for name in ["search_index", "document_index"] {
            assert!(extended.get(name).is_some(), "{name} registered");
        }

        // The full complete-product catalog is base + 2 vector + 3 time-series
        // + 2 search + 2 Cassandra.
        let complete = TypeCatalog::complete_product();
        assert_eq!(complete.len(), base_count + 9);
        assert_eq!(
            TypeCatalog::search_registry().len(),
            2,
            "the search registry is exactly the two descriptors"
        );

        // `complete_product_base()` itself stays free of the extension.
        assert!(base.get("search_index").is_none());
        assert!(base.get("document_index").is_none());
    }

    #[test]
    fn default_matches_first_binary_new() {
        let a = TypeCatalog::default();
        let b = TypeCatalog::first_binary();
        assert!(a.get("kv_store").is_some());
        assert!(b.get("kv_store").is_some());
        assert!(a.get("relational_table").is_some());
        assert!(a.get("document_store").is_some());

        let c = ContainerCatalog::default();
        let d = ContainerCatalog::new();
        assert!(c.types.get("kv_store").is_some());
        assert!(d.types.get("kv_store").is_some());
    }

    #[test]
    fn encryption_reference_is_attached_and_described_without_key_bytes() {
        let mut catalog = ContainerCatalog::new();
        let definition = ContainerDefinition {
            type_name: "kv_store".into(),
            mode: StorageModeChoice::Persistent,
            multi_active: false,
            schema: None,
            encryption: Some(crate::definition::EncryptionDeclaration {
                algorithm: crate::definition::EncryptionAlgorithm::Aes256Gcm,
                key_ref: "vault://tenant/acme/data".into(),
                scope: crate::definition::EncryptionScope::Drives,
            }),
        };
        catalog
            .create_from_definition("acme", "items", &definition)
            .unwrap();
        let described = catalog.describe("acme", "items").unwrap();
        let json = serde_json::to_value(described.encryption.as_ref().unwrap()).unwrap();
        assert_eq!(json["key_ref"], "vault://tenant/acme/data");
        assert!(!json.to_string().contains("key_bytes"));
        assert!(!json.to_string().contains("material"));
    }

    #[test]
    fn memory_mode_refuses_encryption_scope_drives() {
        let mut catalog = ContainerCatalog::new();
        let definition = ContainerDefinition {
            type_name: "kv_store".into(),
            mode: StorageModeChoice::Memory,
            multi_active: false,
            schema: None,
            encryption: Some(crate::definition::EncryptionDeclaration {
                algorithm: crate::definition::EncryptionAlgorithm::Aes256Gcm,
                key_ref: "vault://tenant/acme/data".into(),
                scope: crate::definition::EncryptionScope::Drives,
            }),
        };
        let err = catalog
            .create_from_definition("acme", "items", &definition)
            .unwrap_err();
        assert!(err.to_string().contains("EncryptionScopeInvalid"));
    }

    #[test]
    fn create_refuses_unregistered_type_name() {
        let mut c = ContainerCatalog {
            types: TypeCatalog::empty(),
            product_version: ProductVersion::FIRST_BINARY,
            containers: BTreeMap::new(),
            rows: HashMap::new(),
            production: false,
            uncommitted_puts: AtomicU64::new(0),
            durable_put: None,
            durable_delete: None,
            durable_create: None,
            write_interceptor: None,
        };
        let def = ContainerDefinition {
            type_name: "kv_store".into(),
            mode: StorageModeChoice::Persistent,
            multi_active: false,
            schema: None,
            encryption: None,
        };
        assert!(matches!(
            c.create_from_definition("default", "x", &def),
            Err(TypeError::UnknownType)
        ));
    }

    #[test]
    fn alter_refuses_type_change_allows_additive_schema() {
        let mut c = ContainerCatalog::new();
        let schema = ContainerSchema {
            fields: vec![Field {
                name: "id".into(),
                domain: ValueDomain::Uuid,
                nullable: false,
            }],
        };
        c.create(
            "ns",
            "t",
            L3Model::RelationalTable,
            false,
            Some(schema),
            StorageModeChoice::Persistent,
        )
        .unwrap();

        assert!(matches!(
            c.alter("ns", "t", Some("kv_store"), None, None),
            Err(TypeError::TypeImmutable)
        ));

        let wider = ContainerSchema {
            fields: vec![
                Field {
                    name: "id".into(),
                    domain: ValueDomain::Uuid,
                    nullable: false,
                },
                Field {
                    name: "note".into(),
                    domain: ValueDomain::Utf8,
                    nullable: true,
                },
            ],
        };
        c.alter(
            "ns",
            "t",
            None,
            Some(wider),
            Some(StorageModeChoice::Memory),
        )
        .unwrap();
        let d = c.describe("ns", "t").unwrap();
        assert_eq!(d.schema.as_ref().unwrap().fields.len(), 2);
        assert_eq!(d.mode, StorageModeChoice::Memory);
        assert_eq!(d.model, L3Model::RelationalTable);
    }

    #[test]
    fn type_too_new_refused_on_create() {
        let mut c = ContainerCatalog::new();
        let mut desc = TypeDescriptor::l3_model("relational_table", "Relational Table", true);
        desc.introduced_in = ProductVersion(2);
        c.types.register_descriptor(desc);
        let schema = ContainerSchema {
            fields: vec![Field {
                name: "id".into(),
                domain: ValueDomain::Utf8,
                nullable: false,
            }],
        };
        let err = c
            .create(
                "ns",
                "t",
                L3Model::RelationalTable,
                false,
                Some(schema.clone()),
                StorageModeChoice::Memory,
            )
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("type_too_new")
                && err.contains("relational_table")
                && err.contains("local:1"),
            "{err}"
        );
        c.types.register_descriptor(TypeDescriptor::l3_model(
            "relational_table",
            "Relational Table",
            true,
        ));
        assert!(
            c.create(
                "ns",
                "rt",
                L3Model::RelationalTable,
                false,
                Some(schema),
                StorageModeChoice::Memory,
            )
            .is_ok()
        );
    }

    #[test]
    fn named_container_ids_are_stable_uuid_v5() {
        let mut a = ContainerCatalog::new();
        let mut b = ContainerCatalog::new();
        let id_a = a
            .create(
                "ns",
                "kv",
                L3Model::KvStore,
                false,
                None,
                StorageModeChoice::Persistent,
            )
            .unwrap();
        let id_b = b
            .create(
                "ns",
                "kv",
                L3Model::KvStore,
                false,
                None,
                StorageModeChoice::Persistent,
            )
            .unwrap();
        assert_eq!(id_a.get_version_num(), 5);
        assert_eq!(id_a, id_b);
        assert_eq!(id_a, container_id_for("ns", "kv"));
        assert_ne!(id_a, Uuid::nil());
    }

    #[test]
    fn rename_preserves_rows_drop_does_not() {
        let mut c = ContainerCatalog::new();
        let id = c
            .create(
                "ns",
                "t",
                L3Model::KvStore,
                false,
                None,
                StorageModeChoice::Persistent,
            )
            .unwrap();
        c.put(id, "k", b"v".to_vec()).unwrap();
        c.rename_container("ns", "t", "t__pre_transform_x").unwrap();
        assert!(c.describe("ns", "t").is_err());
        assert_eq!(c.get(id, "k").unwrap(), Some(b"v".as_slice()));
        let id2 = c
            .create(
                "ns",
                "other",
                L3Model::KvStore,
                false,
                None,
                StorageModeChoice::Persistent,
            )
            .unwrap();
        c.put(id2, "a", b"1".to_vec()).unwrap();
        c.drop_container("ns", "other").unwrap();
        assert!(c.get(id2, "a").is_err());
    }

    /// T010 (FR-002/FR-008): the vector extension registers `vector_collection`
    /// (L2 Abstraction) and `vector_search` (L3 StorageModel, schema_required,
    /// snapshot_capable) with complete descriptors, and the ANN L0 primitives
    /// gain non-empty ANN descriptors.
    #[test]
    fn vector_extension_registers_containers_and_ann_descriptors() {
        let cat = TypeCatalog::complete_product();

        let vc = cat.get("vector_collection").expect("vector_collection");
        assert_eq!(vc.level, crate::descriptor::Level::L2);
        assert_eq!(vc.kind, crate::descriptor::Kind::Abstraction);
        assert!(!vc.schema_required);
        assert_eq!(vc.operations, vec!["nearest", "filtered_knn", "knn"]);
        assert_eq!(vc.canonical_version, 1);

        let vs = cat.get("vector_search").expect("vector_search");
        assert_eq!(vs.level, crate::descriptor::Level::L3);
        assert_eq!(vs.kind, crate::descriptor::Kind::StorageModel);
        assert!(vs.schema_required);
        assert!(vs.snapshot_capable);

        for name in ["hnsw", "scann", "kd_tree"] {
            let d = cat.get(name).unwrap_or_else(|| panic!("{name}"));
            let ann = d.ann.as_ref().unwrap_or_else(|| panic!("{name} ann"));
            assert!(!ann.operations.is_empty(), "{name} ann ops");
            assert!(!ann.params.is_empty(), "{name} ann params");
            // Baseline top-level ops stay empty (017 isolation contract).
            assert!(d.operations.is_empty(), "{name} top-level ops");
        }
        // `vector` L0 name gains a real vector ANN descriptor too.
        assert!(cat.get("vector").unwrap().ann.is_some());

        // The two containers are resolvable through the catalog.
        assert!(cat.resolve("Vector Collection").is_some());
        // base + 2 vector + 3 time-series (`021` T031) + 2 search (`023`) + 2
        // Cassandra (`024`); the baseline set stays untouched, which
        // `registration_is_additive_over_the_baseline` proves.
        assert_eq!(cat.len(), TypeCatalog::complete_product_base().len() + 9);
    }

    /// The `vector_collection` container is creatable through the L3 model path.
    #[test]
    fn vector_collection_is_creatable() {
        let mut c = ContainerCatalog {
            types: TypeCatalog::complete_product(),
            product_version: ProductVersion::FIRST_BINARY,
            containers: BTreeMap::new(),
            rows: HashMap::new(),
            production: false,
            uncommitted_puts: AtomicU64::new(0),
            durable_put: None,
            durable_delete: None,
            durable_create: None,
            write_interceptor: None,
        };
        let id = c
            .create(
                "ns",
                "embeddings",
                L3Model::VectorCollection,
                false,
                None,
                StorageModeChoice::Persistent,
            )
            .unwrap();
        let d = c.describe("ns", "embeddings").unwrap();
        assert_eq!(d.id, id);
        assert_eq!(d.model, L3Model::VectorCollection);
    }

    /// `026` T012: a persistent container's delete runs the durable hook before
    /// the in-memory row is removed; a hook error leaves the row and reports.
    #[test]
    fn durable_delete_waits_before_map_remove() {
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicBool, Ordering};

        let mut c = ContainerCatalog::new();
        let id = c
            .create(
                "ns",
                "rows",
                L3Model::KvStore,
                false,
                None,
                StorageModeChoice::Persistent,
            )
            .unwrap();
        c.put(id, "k", b"v".to_vec()).unwrap();

        let called = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&called);
        let fail: DurableDeleteHook = Arc::new(move |cid, key| {
            assert_eq!(cid, id);
            assert_eq!(key, "k");
            flag.store(true, Ordering::SeqCst);
            Err("wal down".into())
        });
        c.set_durable_delete_hook(Some(fail));
        assert!(c.delete_row(id, "k").is_err());
        assert!(called.load(Ordering::SeqCst), "hook ran before map remove");
        assert_eq!(c.get(id, "k").unwrap(), Some(&b"v"[..]));

        let ok: DurableDeleteHook = Arc::new(|_, _| Ok(()));
        c.set_durable_delete_hook(Some(ok));
        assert!(c.delete_row(id, "k").unwrap());
        assert_eq!(c.get(id, "k").unwrap(), None);

        // Memory mode never calls the hook.
        let mem = c
            .create(
                "ns",
                "cache",
                L3Model::KvStore,
                false,
                None,
                StorageModeChoice::Memory,
            )
            .unwrap();
        c.put(mem, "k", b"v".to_vec()).unwrap();
        let seen = Arc::new(Mutex::new(false));
        let seen_hook = Arc::clone(&seen);
        let hook: DurableDeleteHook = Arc::new(move |_, _| {
            *seen_hook.lock().unwrap() = true;
            Ok(())
        });
        c.set_durable_delete_hook(Some(hook));
        assert!(c.delete_row(mem, "k").unwrap());
        assert!(!*seen.lock().unwrap());
    }

    /// `030` T010: a production catalog holding one persistent container.
    fn production_catalog_with_container() -> (ContainerCatalog, ContainerId) {
        let mut c = ContainerCatalog::new();
        let id = c
            .create(
                "ns",
                "rows",
                L3Model::KvStore,
                false,
                None,
                StorageModeChoice::Persistent,
            )
            .unwrap();
        c.set_production(true);
        (c, id)
    }

    /// `030` T010 (FR-003): the synchronous `put` is refused by name and no
    /// durable hook is offered as a fallback.
    #[test]
    fn production_catalog_refuses_put_with_commit_requires_async() {
        let (mut c, id) = production_catalog_with_container();
        let err = c.put(id, "k", b"v".to_vec()).unwrap_err();
        assert_eq!(err, TypeError::CommitRequiresAsync);
        assert_eq!(err.to_string(), "commit_requires_async");
        assert_eq!(err.to_string(), TypeError::CommitRequiresAsync.to_string());
    }

    /// `030` T010 (FR-003): the mirrored dual-write insert is refused too.
    #[test]
    fn production_catalog_refuses_put_mirrored_with_commit_requires_async() {
        let (mut c, id) = production_catalog_with_container();
        let err = c.put_mirrored(id, "k", b"v".to_vec()).unwrap_err();
        assert_eq!(err, TypeError::CommitRequiresAsync);
    }

    /// `030` T010 (FR-003): a synchronous delete is refused even when the row
    /// exists, so a production process never acknowledges a local unlink.
    #[test]
    fn production_catalog_refuses_delete_row_with_commit_requires_async() {
        let (mut c, id) = production_catalog_with_container();
        c.set_production(false);
        c.put(id, "k", b"v".to_vec()).unwrap();
        c.set_production(true);
        let err = c.delete_row(id, "k").unwrap_err();
        assert_eq!(err, TypeError::CommitRequiresAsync);
        assert_eq!(c.get(id, "k").unwrap(), Some(b"v".as_slice()));
    }

    /// `030` T010 (FR-003): a refusal changes nothing — the projection is
    /// byte-identical before and after the refused call.
    #[test]
    fn a_production_refusal_leaves_rows_byte_identical() {
        let (mut c, id) = production_catalog_with_container();
        c.set_production(false);
        c.put(id, "k", b"v".to_vec()).unwrap();
        c.put(id, "other", b"kept".to_vec()).unwrap();
        c.set_production(true);
        let before = format!("{:?}", c.rows);

        let _ = c.put(id, "k", b"replaced".to_vec());
        let _ = c.put_mirrored(id, "k", b"mirrored".to_vec());
        let _ = c.delete_row(id, "k");

        assert_eq!(format!("{:?}", c.rows), before, "rows changed by a refusal");
        assert_eq!(c.get(id, "k").unwrap(), Some(b"v".as_slice()));
    }

    /// `030` T010 (FR-003): tests keep today's synchronous behaviour because
    /// `ContainerCatalog::new()` is not a production catalog.
    #[test]
    fn a_non_production_catalog_keeps_the_synchronous_put() {
        let mut c = ContainerCatalog::new();
        let id = c
            .create(
                "ns",
                "rows",
                L3Model::KvStore,
                false,
                None,
                StorageModeChoice::Persistent,
            )
            .unwrap();
        assert!(!c.is_production());
        c.put(id, "k", b"v".to_vec()).unwrap();
        assert_eq!(c.get(id, "k").unwrap(), Some(b"v".as_slice()));
        c.put_mirrored(id, "k", b"v2".to_vec()).unwrap();
        assert_eq!(c.get(id, "k").unwrap(), Some(b"v2".as_slice()));
        assert!(c.delete_row(id, "k").unwrap());
        assert_eq!(c.get(id, "k").unwrap(), None);
        assert_eq!(c.uncommitted_put_count(), 0);
    }

    /// `030` T010/T013 (FR-002): `put_committed` is the production insert — it
    /// writes the projection, runs no hook, and tombstones without a hook.
    #[test]
    fn put_committed_inserts_a_row_and_runs_no_durable_hook() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (mut c, id) = production_catalog_with_container();
        let put_called = Arc::new(AtomicBool::new(false));
        let delete_called = Arc::new(AtomicBool::new(false));
        let put_flag = Arc::clone(&put_called);
        let delete_flag = Arc::clone(&delete_called);
        c.set_durable_hooks(
            Some(Arc::new(move |_, _, _, _| {
                put_flag.store(true, Ordering::SeqCst);
                Ok(())
            })),
            None,
        );
        c.set_durable_delete_hook(Some(Arc::new(move |_, _| {
            delete_flag.store(true, Ordering::SeqCst);
            Ok(())
        })));

        c.put_committed(id, b"committed-key", b"encoded-value", false)
            .unwrap();
        assert_eq!(
            c.get(id, "committed-key").unwrap(),
            Some(b"encoded-value".as_slice())
        );
        assert!(
            !put_called.load(Ordering::SeqCst),
            "put_committed ran a hook"
        );
        assert!(!delete_called.load(Ordering::SeqCst));

        c.put_committed(id, b"committed-key", b"", true).unwrap();
        assert_eq!(c.get(id, "committed-key").unwrap(), None);
        assert!(
            !delete_called.load(Ordering::SeqCst),
            "tombstone ran a hook"
        );

        // A key the commit deletes before any projection is not an error, and
        // the projection of an unknown container is refused, not invented.
        assert_eq!(
            c.put_committed(id, b"absent", b"", true),
            Ok(()),
            "tombstoning an unprojected key is a no-op"
        );
        assert_eq!(
            c.put_committed(ContainerId::from_u128(7), b"k", b"v", false),
            Err(TypeError::NotFound)
        );

        // `put_committed` is the row insert for a *test* catalog too.
        let mut test_cat = ContainerCatalog::new();
        let test_id = test_cat
            .create(
                "ns",
                "rows",
                L3Model::KvStore,
                false,
                None,
                StorageModeChoice::Persistent,
            )
            .unwrap();
        test_cat
            .put_committed(test_id, b"k", b"v", false)
            .expect("non-production put_committed");
    }

    /// `030` T010/T013 (FR-019): `replace_rows` is a hydration/replay gate; both
    /// markers install the projection verbatim and neither acknowledges a write.
    #[test]
    fn replace_rows_accepts_only_the_row_materialization_marker() {
        let mut c = ContainerCatalog::new();
        let id = c
            .create(
                "ns",
                "rows",
                L3Model::KvStore,
                false,
                None,
                StorageModeChoice::Persistent,
            )
            .unwrap();

        let mut hydrated = HashMap::new();
        hydrated.insert("h".to_string(), b"1".to_vec());
        c.replace_rows(id, hydrated, RowMaterialization::Hydration)
            .unwrap();
        assert_eq!(c.get(id, "h").unwrap(), Some(b"1".as_slice()));

        let mut replayed = HashMap::new();
        replayed.insert("r".to_string(), b"2".to_vec());
        c.replace_rows(id, replayed, RowMaterialization::Replay)
            .unwrap();
        assert_eq!(c.get(id, "h").unwrap(), None);
        assert_eq!(c.get(id, "r").unwrap(), Some(b"2".as_slice()));
    }

    /// `030` T011/T014 (FR-023): a refused synchronous put is counted even when
    /// the caller discards the error, through `uncommitted_put_count()`.
    #[test]
    fn an_uncommitted_put_in_a_production_process_is_counted() {
        let (mut c, id) = production_catalog_with_container();
        assert_eq!(c.uncommitted_put_count(), 0, "counter starts at zero");

        let _ = c.put(id, "k", b"v".to_vec());
        assert_eq!(c.uncommitted_put_count(), 1, "a refused put is counted");

        // `delete_row` also refuses and is counted by the same counter.
        let _ = c.delete_row(id, "k");
        assert_eq!(c.uncommitted_put_count(), 2);
    }
    /// `031` FR-024 / INV-006: ordered page iteration returns a bounded slice,
    /// an exact continuation cursor, and honors wildcard matching without
    /// scanning/materializing the full key set.
    #[test]
    fn keys_page_is_ordered_bounded_and_continuation_exact() {
        let mut c = ContainerCatalog::new();
        let id = c
            .create(
                "ns",
                "s3",
                L3Model::KvStore,
                false,
                None,
                StorageModeChoice::Persistent,
            )
            .unwrap();
        for key in ["p/03", "p/01", "p/02", "p/05", "p/04", "q/01"] {
            c.put(id, key, b"x".to_vec()).unwrap();
        }
        let (page1, cursor1) = c.keys_page(id, None, 2, Some("p/*")).unwrap();
        assert_eq!(page1, vec!["p/01", "p/02"]);
        assert_eq!(cursor1.as_deref(), Some("p/02"));
        let (page2, cursor2) = c
            .keys_page(id, cursor1.as_deref(), 2, Some("p/*"))
            .unwrap();
        assert_eq!(page2, vec!["p/03", "p/04"]);
        assert_eq!(cursor2.as_deref(), Some("p/04"));
        let (page3, cursor3) = c
            .keys_page(id, cursor2.as_deref(), 2, Some("p/*"))
            .unwrap();
        assert_eq!(page3, vec!["p/05"]);
        assert_eq!(cursor3, None, "exhausted page must not advertise a token");
        // A page larger than the remaining matches is exhausted, not truncated.
        let (all, cursor) = c.keys_page(id, None, 100, Some("q/*")).unwrap();
        assert_eq!(all, vec!["q/01"]);
        assert_eq!(cursor, None);
        // `scan` keeps its cursor-index semantics over the ordered map.
        let (next, first) = c.scan(id, 0, 2, Some("p/*")).unwrap();
        assert_eq!(first, vec!["p/01", "p/02"]);
        assert_eq!(next, 2);
        let (next, second) = c.scan(id, next, 2, Some("p/*")).unwrap();
        assert_eq!(second, vec!["p/03", "p/04"]);
        assert_eq!(next, 4);
        let (next, third) = c.scan(id, next, 2, Some("p/*")).unwrap();
        assert_eq!(third, vec!["p/05"]);
        assert_eq!(next, 0, "final scan page terminates the cursor");
    }

    /// `031` INV-005: namespace page iteration is ordered by name and does not
    /// duplicate or omit containers around the cursor.
    #[test]
    fn containers_in_namespace_page_is_ordered_and_cursor_exact() {
        let mut c = ContainerCatalog::new();
        for name in ["zeta", "alpha", "gamma", "beta"] {
            c.create(
                "ns",
                name,
                L3Model::KvStore,
                false,
                None,
                StorageModeChoice::Persistent,
            )
            .unwrap();
        }
        c.create(
            "other",
            "a",
            L3Model::KvStore,
            false,
            None,
            StorageModeChoice::Persistent,
        )
        .unwrap();
        let (page1, next1, more1) = c.containers_in_namespace_page("ns", None, 2);
        assert_eq!(
            page1.iter().map(|x| x.name.as_str()).collect::<Vec<_>>(),
            vec!["alpha", "beta"]
        );
        assert_eq!(next1.as_deref(), Some("beta"));
        assert!(more1);
        let (page2, next2, more2) =
            c.containers_in_namespace_page("ns", next1.as_deref(), 2);
        assert_eq!(
            page2.iter().map(|x| x.name.as_str()).collect::<Vec<_>>(),
            vec!["gamma", "zeta"]
        );
        assert_eq!(next2, None);
        assert!(!more2);
        assert!(
            c.containers_in_namespace_page("other", None, 10)
                .0
                .iter()
                .all(|x| x.namespace.as_str() == "other")
        );
    }

}
