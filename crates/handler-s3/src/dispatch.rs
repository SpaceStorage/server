//! Classify-gated S3 API verbs via shared `PlannerEngine` (005 T086).

use std::collections::BinaryHeap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use spacestorage_authz::{PrincipalStore, Verb};
use spacestorage_commit::CommitService;
use spacestorage_compat::{
    ClassifyOutcome, CompatError, DialectProfile, LimitServices, PrincipalHold, ProtocolId,
    classify_outcome, record_must_not,
};
use spacestorage_query::options::Sourced;
use spacestorage_query::{
    CancelToken, LogicalRequest, PlannerEngine, QueryEngine, QueryOptions, QueryResult, QuorumAck,
};
use spacestorage_types::{ContainerCatalog, ContainerId};

use crate::etag::{multipart_etag, single_part_etag};
use crate::meta::{self, ObjectMeta};
use crate::multipart::MultipartRegistry;
use crate::xml::{
    bucket_location_xml, complete_multipart_upload_result, delete_objects_result_xml,
    initiate_multipart_xml, list_buckets_xml, list_multipart_uploads_xml, list_objects_v2_xml,
    client_hidden_bucket_refusal, is_hidden_system_container, list_parts_xml,
    parse_complete_multipart_parts, parse_delete_keys, s3_bucket_list_name, s3_bucket_name_valid,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectReply {
    pub bytes: Vec<u8>,
    pub status: u16,
    pub headers: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum S3Reply {
    Ok,
    /// DELETE / AbortMultipartUpload — AWS returns 204.
    NoContent,
    OkHeaders(Vec<(String, String)>),
    Xml(String),
    Body(ObjectReply),
    Head {
        content_length: u64,
        headers: Vec<(String, String)>,
    },
    /// Logical object stored as fixed-window chunks. The handler writes one window at a time.
    ChunkedObject {
        bucket: String,
        key: String,
        staging: String,
        total: u64,
        chunk_count: u32,
        window: usize,
        headers: Vec<(String, String)>,
        status: u16,
        range: Option<(usize, usize)>,
    },
    Error {
        code: String,
        message: String,
    },
}

pub struct SessionState {
    pub catalog: Arc<RwLock<ContainerCatalog>>,
    pub namespace: String,
    pub profile: DialectProfile,
    pub multipart: Arc<RwLock<MultipartRegistry>>,
    pub limit_services: LimitServices,
    pub principal_hold: Option<PrincipalHold>,
    pub tenancy: Option<Arc<spacestorage_tenancy::Tenancy>>,
    pub connection_quota: Option<spacestorage_tenancy::ConnectionQuotaHold>,
    pub principal: Option<String>,
    pub region: String,
    /// `ensure_<model>` passed to the type op. Default `ensure_object_collection` (T022).
    pub bucket_type_op: String,
    pub query_options: QueryOptions,
    /// When false, refuse data ops (FR-006 unbound principal).
    pub namespace_bound: bool,
    pub multipart_max_parts: u32,
    pub multipart_min_part: u64,
    /// Closed-vocabulary bits from the 014 access key (`Verb`).
    pub grants: u16,
    /// `x-spacestorage-type` for the next CreateBucket, if the client set one.
    pub requested_type: Option<String>,
    /// `x-spacestorage-opt-*` pairs for the next CreateBucket.
    pub requested_opts: Vec<(String, String)>,
    /// `030` T042: wired commit service; when present, container creation is
    /// committed asynchronously and the synchronous create path refuses.
    pub commit: Option<Arc<dyn CommitService>>,
    /// Last counted acks from a commit-path `exec_async` / quorum read (`030` T077).
    pub last_quorum_ack: Option<QuorumAck>,
    pub production_profile: bool,
    pub tenant_principals: Option<Arc<PrincipalStore>>,
    /// Copied from the handler. False on the shipped daemon.
    pub allow_demo_auth: bool,
}

impl SessionState {
    pub fn demo(catalog: Arc<RwLock<ContainerCatalog>>) -> Self {
        Self {
            catalog,
            namespace: "demo".into(),
            profile: DialectProfile::HandlersComplete,
            multipart: Arc::new(RwLock::new(MultipartRegistry::default())),
            limit_services: LimitServices::built_in(),
            principal_hold: None,
            tenancy: None,
            connection_quota: None,
            principal: None,
            region: "us-east-1".into(),
            bucket_type_op: "ensure_object_collection".into(),
            query_options: QueryOptions::default(),
            namespace_bound: true,
            multipart_max_parts: 10_000,
            multipart_min_part: 5 * 1024 * 1024,
            grants: Verb::IMPLICIT_TENANT.bits(),
            requested_type: None,
            requested_opts: Vec::new(),
            commit: None,
            last_quorum_ack: None,
            production_profile: false,
            tenant_principals: None,
            allow_demo_auth: false,
        }
    }

    pub fn with_commit(mut self, commit: Arc<dyn CommitService>) -> Self {
        self.commit = Some(commit);
        self
    }

    pub fn with_multipart_limits(mut self, min_part: u64, max_parts: u32) -> Self {
        self.multipart_min_part = min_part;
        self.multipart_max_parts = max_parts;
        self.multipart = Arc::new(RwLock::new(MultipartRegistry::new(
            std::time::Duration::from_secs(24 * 3600),
            min_part,
            max_parts,
        )));
        self
    }

    fn engine(&self) -> PlannerEngine {
        let mut engine = PlannerEngine::new(Arc::clone(&self.catalog));
        if let Some(t) = &self.tenancy {
            engine = engine.with_tenancy(Arc::clone(t));
        }
        if let Some(commit) = &self.commit {
            engine = engine.with_commit(Arc::clone(commit));
        }
        engine
    }

    fn exec_opts(&self) -> QueryOptions {
        let mut options = self.query_options.clone();
        if let Some(login) = self.principal.as_deref() {
            options.principal = Some(login.to_string());
        }
        options
    }

    fn capture_quorum(&mut self, result: &QueryResult) {
        self.last_quorum_ack = result.quorum_ack;
    }

    /// `X-SpaceStorage-Applied-Quorum` from counted acks (`030` FR-015).
    pub fn applied_quorum_headers(&self) -> Vec<(String, String)> {
        let Some(ack) = self.last_quorum_ack else {
            return Vec::new();
        };
        vec![(
            "X-SpaceStorage-Applied-Quorum".into(),
            format_applied_quorum_header(&ack),
        )]
    }

    fn is_persistent_write(&self, req: &LogicalRequest) -> bool {
        let container = match req {
            LogicalRequest::Object { container, .. }
            | LogicalRequest::Mutate { container, .. }
            | LogicalRequest::KeyDelete { container, .. } => container.as_str(),
            _ => return false,
        };
        self.catalog
            .read()
            .expect("catalog")
            .describe(&self.namespace, container)
            .map(|c| {
                matches!(
                    c.mode,
                    spacestorage_types::StorageModeChoice::Persistent
                        | spacestorage_types::StorageModeChoice::Hybrid
                )
            })
            .unwrap_or(false)
    }

    fn needs_async_execute(&self, req: &LogicalRequest) -> bool {
        if self.commit.is_none() {
            return false;
        }
        if self.is_persistent_write(req) {
            return true;
        }
        match req {
            LogicalRequest::Point { .. } | LogicalRequest::KeyGet { .. } => {
                spacestorage_query::nonlocal_read_level(&self.exec_opts()).is_some()
            }
            _ => false,
        }
    }

    async fn run_query_fut(
        engine: PlannerEngine,
        namespace: String,
        req: LogicalRequest,
        opts: QueryOptions,
        cancel: CancelToken,
        async_path: bool,
    ) -> Result<QueryResult, spacestorage_query::ExecError> {
        if async_path {
            engine
                .execute(&namespace, "s3", "s3", req, opts, cancel)
                .await
        } else {
            tokio::task::spawn_blocking(move || {
                engine.execute_blocking(&namespace, "s3", "s3", req, opts, cancel)
            })
            .await
            .unwrap_or_else(|join| {
                Err(spacestorage_query::ExecError::NotSupported(join.to_string()))
            })
        }
    }

    fn run_query(&mut self, req: LogicalRequest) -> Result<QueryResult, S3Reply> {
        let engine = self.engine();
        let namespace = self.namespace.clone();
        let opts = self.exec_opts();
        let cancel = CancelToken::new();
        let async_path = self.needs_async_execute(&req);

        // Persistent writes with a commit service must be awaited (`030` T122).
        // Never `Handle::block_on` a request-path write.
        if self.commit.is_some() && self.is_persistent_write(&req) {
            return Err(map_exec_error(spacestorage_query::ExecError::NotSupported(
                "commit_requires_async".into(),
            )));
        }
        if self.commit.is_some() && async_path {
            return Err(map_exec_error(spacestorage_query::ExecError::NotSupported(
                "commit_requires_async".into(),
            )));
        }

        let outcome: Result<QueryResult, spacestorage_query::ExecError> =
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let multithreaded = matches!(
                    handle.runtime_flavor(),
                    tokio::runtime::RuntimeFlavor::MultiThread
                );
                if multithreaded && async_path {
                    tokio::task::block_in_place(|| {
                        handle.block_on(Self::run_query_fut(
                            engine, namespace, req, opts, cancel, async_path,
                        ))
                    })
                } else if async_path {
                    Err(spacestorage_query::ExecError::NotSupported(
                        "commit_requires_async".into(),
                    ))
                } else {
                    engine.execute_blocking(&namespace, "s3", "s3", req, opts, cancel)
                }
            } else if async_path {
                Err(spacestorage_query::ExecError::NotSupported(
                    "commit_requires_async".into(),
                ))
            } else {
                engine.execute_blocking(&namespace, "s3", "s3", req, opts, cancel)
            };

        let result = outcome.map_err(map_exec_error)?;
        self.capture_quorum(&result);
        Ok(result)
    }

    /// Awaited query execution for async protocol handlers (WebDAV, S3 `dispatch_async`).
    pub async fn run_query_async(&mut self, req: LogicalRequest) -> Result<QueryResult, S3Reply> {
        let engine = self.engine();
        let namespace = self.namespace.clone();
        let opts = self.exec_opts();
        let cancel = CancelToken::new();
        let async_path = self.needs_async_execute(&req);
        let outcome = Self::run_query_fut(engine, namespace, req, opts, cancel, async_path).await;
        let result = outcome.map_err(map_exec_error)?;
        self.capture_quorum(&result);
        Ok(result)
    }

    /// Read-path catalog access — refuses persistent writes when a commit
    /// service is wired (`030` T076).
    fn exec(&mut self, req: LogicalRequest) -> Result<QueryResult, S3Reply> {
        if self.commit.is_some() && self.is_persistent_write(&req) {
            return Err(map_exec_error(spacestorage_query::ExecError::NotSupported(
                "commit_requires_async".into(),
            )));
        }
        self.run_query(req)
    }

    /// Durable write path. With a commit service, persistent writes must use
    /// [`Self::run_query_async`] (`030` T122); this sync wrapper refuses them.
    fn exec_async(&mut self, req: LogicalRequest) -> Result<QueryResult, S3Reply> {
        if self.commit.is_some() && self.is_persistent_write(&req) {
            return Err(map_exec_error(spacestorage_query::ExecError::NotSupported(
                "commit_requires_async".into(),
            )));
        }
        self.run_query(req)
    }

    #[cfg(test)]
    fn test_exec(&mut self, req: LogicalRequest) -> Result<QueryResult, S3Reply> {
        self.exec(req)
    }

    /// `030` T042: async create-or-describe. With a commit service wired, this
    /// awaits `create_container` off the catalog guard; without one (the
    /// first-binary profile / unit tests), the async engine falls back to the
    /// local path.
    pub async fn ensure_bucket(&self, bucket: &str, type_op: Option<&str>) -> Result<(), S3Reply> {
        let op = type_op.unwrap_or(self.bucket_type_op.as_str());
        let engine = self.engine();
        engine
            .execute(
                &self.namespace,
                "s3",
                "s3",
                LogicalRequest::TypeOp {
                    container: bucket.into(),
                    op: op.into(),
                },
                self.exec_opts(),
                CancelToken::new(),
            )
            .await
            .map(|_| ())
            .map_err(map_exec_error)
    }

    /// Synchronous create-or-describe used only when no commit service is
    /// wired. With a commit service this refuses instead of creating locally.
    fn ensure_bucket_sync(&self, bucket: &str, type_op: Option<&str>) -> Result<(), S3Reply> {
        if self.commit.is_some() {
            return Err(S3Reply::Error {
                code: "InternalError".into(),
                message: "commit_requires_async".into(),
            });
        }
        let op = type_op.unwrap_or(self.bucket_type_op.as_str());
        let engine = self.engine();
        engine
            .execute_blocking(
                &self.namespace,
                "s3",
                "s3",
                LogicalRequest::TypeOp {
                    container: bucket.into(),
                    op: op.into(),
                },
                self.exec_opts(),
                CancelToken::new(),
            )
            .map_err(map_exec_error)?;
        Ok(())
    }

    pub async fn ensure_bucket_if_missing(
        &self,
        bucket: &str,
        type_op: Option<&str>,
    ) -> Result<(), S3Reply> {
        if self.bucket_exists(bucket) {
            return Ok(());
        }
        self.ensure_bucket(bucket, type_op).await
    }

    pub(crate) async fn prepare_upload_container(&self) -> Result<(), S3Reply> {
        self.ensure_bucket_if_missing(UPLOAD_CONTAINER, Some("ensure_object_collection"))
            .await
    }

    pub async fn create_bucket_async(&mut self, bucket: &str) -> S3Reply {
        if !s3_bucket_name_valid(bucket) {
            return S3Reply::Error {
                code: "InvalidBucketName".into(),
                message: bucket.into(),
            };
        }
        if self.bucket_exists(bucket) {
            return S3Reply::Error {
                code: "BucketAlreadyOwnedByYou".into(),
                message: bucket.into(),
            };
        }
        let requested = self.requested_type.take();
        let opts = std::mem::take(&mut self.requested_opts);
        let op = requested
            .as_deref()
            .map(map_type_op)
            .unwrap_or_else(|| self.bucket_type_op.clone());
        match self.ensure_bucket(bucket, Some(&op)).await {
            Ok(()) => {
                if !opts.is_empty() {
                    store_bucket_opts_async(self, bucket, &opts).await;
                }
                S3Reply::Ok
            }
            Err(e) => e,
        }
    }

    fn create_bucket_sync(&mut self, bucket: &str) -> S3Reply {
        if !s3_bucket_name_valid(bucket) {
            return S3Reply::Error {
                code: "InvalidBucketName".into(),
                message: bucket.into(),
            };
        }
        if self.bucket_exists(bucket) {
            return S3Reply::Error {
                code: "BucketAlreadyOwnedByYou".into(),
                message: bucket.into(),
            };
        }
        let requested = self.requested_type.take();
        let opts = std::mem::take(&mut self.requested_opts);
        let op = requested
            .as_deref()
            .map(map_type_op)
            .unwrap_or_else(|| self.bucket_type_op.clone());
        match self.ensure_bucket_sync(bucket, Some(&op)) {
            Ok(()) => {
                if !opts.is_empty() {
                    store_bucket_opts(self, bucket, &opts);
                }
                S3Reply::Ok
            }
            Err(e) => e,
        }
    }

    fn bucket_exists(&self, bucket: &str) -> bool {
        self.catalog
            .read()
            .expect("catalog")
            .describe(&self.namespace, bucket)
            .is_ok()
    }

    fn bucket_empty(&mut self, bucket: &str) -> Result<bool, S3Reply> {
        Ok(!self.bucket_has_user_keys(bucket)?
            && !bucket_has_multipart_uploads(self, bucket)?)
    }

    async fn bucket_empty_async(&mut self, bucket: &str) -> Result<bool, S3Reply> {
        Ok(!self.bucket_has_user_keys_async(bucket).await?
            && !bucket_has_multipart_uploads_async(self, bucket).await?)
    }

    /// Whether the bucket has any user-visible object key (`FR-027` pagination
    /// honesty: one catalog page, not `catalog.keys`).
    fn bucket_has_user_keys(&self, bucket: &str) -> Result<bool, S3Reply> {
        if !self.bucket_exists(bucket) {
            return Err(S3Reply::Error {
                code: "NoSuchBucket".into(),
                message: bucket.into(),
            });
        }
        require_read_quorum(self, bucket)?;
        let (page, _) = list_keys_page_from_catalog(self, bucket, "", None, 1)?;
        Ok(!page.is_empty())
    }

    async fn bucket_has_user_keys_async(&self, bucket: &str) -> Result<bool, S3Reply> {
        if !self.bucket_exists(bucket) {
            return Err(S3Reply::Error {
                code: "NoSuchBucket".into(),
                message: bucket.into(),
            });
        }
        require_read_quorum_async(self, bucket).await?;
        let (page, _) = list_keys_page_from_catalog(self, bucket, "", None, 1)?;
        Ok(!page.is_empty())
    }

    /// `Ok(false)` only when the point read succeeded and the key is absent.
    /// A quorum miss or `exec` error fails closed so `If-None-Match: *` cannot
    /// overwrite a key the session could not confirm (FR-009).
    ///
    /// Public so the `object_layer` facade exposes it to non-S3 dialects (022 R2).
    pub fn object_key_exists(&mut self, bucket: &str, key: &str) -> Result<bool, S3Reply> {
        if !self.bucket_exists(bucket) {
            return Ok(false);
        }
        require_read_quorum(self, bucket)?;
        match self.exec(LogicalRequest::Point {
            container: bucket.into(),
            key: key.into(),
        }) {
            Ok(r) => Ok(!r.rows.is_empty()),
            Err(e) => Err(e),
        }
    }

    /// Awaited [`Self::object_key_exists`] for request-path writes (`030` T122).
    pub async fn object_key_exists_async(
        &mut self,
        bucket: &str,
        key: &str,
    ) -> Result<bool, S3Reply> {
        if !self.bucket_exists(bucket) {
            return Ok(false);
        }
        require_read_quorum_async(self, bucket).await?;
        match self
            .run_query_async(LogicalRequest::Point {
                container: bucket.into(),
                key: key.into(),
            })
            .await
        {
            Ok(r) => Ok(!r.rows.is_empty()),
            Err(e) => Err(e),
        }
    }

    /// Whether `key` is present in the local catalog row map (no quorum read).
    /// Used on write paths only for HTTP semantics (e.g. WebDAV `201` vs `204`)
    /// where a session `X-SpaceStorage-Quorum` write override must not force a
    /// nested blocking quorum read inside an async handler.
    pub fn local_object_key_present(&self, bucket: &str, key: &str) -> bool {
        if !self.bucket_exists(bucket) {
            return false;
        }
        let cat = self.catalog.read().expect("catalog");
        let Ok(described) = cat.describe(&self.namespace, bucket) else {
            return false;
        };
        match cat.keys(described.id) {
            Ok(keys) => keys.iter().any(|k| k == key),
            Err(_) => false,
        }
    }

    /// Key listing from the container row map. Avoids `LogicalRequest::Scan`, which
    /// blocked the live TCP harness under the default write quorum.
    /// A session read quorum this process cannot meet fails closed (FR-009).
    fn user_keys(&self, bucket: &str) -> Result<Vec<String>, S3Reply> {
        if !self.bucket_exists(bucket) {
            return Err(S3Reply::Error {
                code: "NoSuchBucket".into(),
                message: bucket.into(),
            });
        }
        require_read_quorum(self, bucket)?;
        self.user_keys_local(bucket)
    }

    async fn user_keys_async(&self, bucket: &str) -> Result<Vec<String>, S3Reply> {
        if !self.bucket_exists(bucket) {
            return Err(S3Reply::Error {
                code: "NoSuchBucket".into(),
                message: bucket.into(),
            });
        }
        require_read_quorum_async(self, bucket).await?;
        self.user_keys_local(bucket)
    }

    fn user_keys_local(&self, bucket: &str) -> Result<Vec<String>, S3Reply> {
        let cat = self.catalog.read().expect("catalog");
        let described = cat
            .describe(&self.namespace, bucket)
            .map_err(|e| S3Reply::Error {
                code: "NoSuchBucket".into(),
                message: e.to_string(),
            })?;
        let id = described.id;
        let keys = cat.keys(id).map_err(|e| S3Reply::Error {
            code: "InternalError".into(),
            message: e.to_string(),
        })?;
        Ok(keys.into_iter().filter(|k| !k.starts_with('\0')).collect())
    }

    fn require_grant(&self, verb: Verb) -> Result<(), S3Reply> {
        if Verb::from_bits(self.grants).contains(verb) {
            Ok(())
        } else {
            Err(S3Reply::Error {
                code: "AccessDenied".into(),
                message: "insufficient grants".into(),
            })
        }
    }
}

/// Wire format for `X-SpaceStorage-Applied-Quorum` (`030` SC-004).
pub fn format_applied_quorum_header(ack: &QuorumAck) -> String {
    let committed = spacestorage_commit::Committed {
        container_id: ContainerId::nil(),
        key: Vec::new(),
        version: spacestorage_commit::CommittedVersion {
            op_id: ContainerId::nil(),
            hlc: spacestorage_commit::HlcStamp {
                domain_id: String::new(),
                physical_micros: 0,
                logical: 0,
                node_id: ContainerId::nil(),
            },
            tombstone: false,
            token: None,
        },
        durable_acks: ack.durable_acks,
        required: ack.required,
        non_durable_acks: ack.non_durable_acks,
        applied_level: ack.applied_level,
        crash_durable: ack.crash_durable,
        interim: ack.interim,
        idempotent_replay: false,
        attempts: 1,
    };
    spacestorage_commit::format_surface_report(&committed)
}

fn map_exec_error(e: spacestorage_query::ExecError) -> S3Reply {
    let is_timeout = matches!(e, spacestorage_query::ExecError::Timeout);
    let msg = e.to_string();
    if is_timeout {
        // A request that exceeds its timeout maps to the shared
        // `RequestTimeout` cause (`504` on the wire) instead of a generic
        // `InternalError`, so WebDAV/`019` S3 agree (FR-064).
        S3Reply::Error {
            code: "RequestTimeout".into(),
            message: msg,
        }
    } else if msg.contains("quorum") || msg.contains("Quorum") {
        S3Reply::Error {
            code: "QuorumUnsatisfiable".into(),
            message: msg,
        }
    } else if msg.contains("unknown_type") {
        S3Reply::Error {
            code: "InvalidArgument".into(),
            message: msg,
        }
    } else {
        S3Reply::Error {
            code: "InternalError".into(),
            message: msg,
        }
    }
}

fn refuse(verb: &str, err: CompatError) -> S3Reply {
    record_must_not(ProtocolId::S3.as_str(), verb);
    S3Reply::Error {
        code: err.code().into(),
        message: err.to_string(),
    }
}

/// HTTP router MustNot short-circuit (before IR) for verbs outside the classified MUST set.
pub fn compat_must_not_reply(verb: &str) -> S3Reply {
    refuse(
        verb,
        CompatError::CompatMustNot {
            protocol: ProtocolId::S3.as_str().into(),
            verb: verb.into(),
        },
    )
}

/// Thread `X-SpaceStorage-Quorum` / `X-SpaceStorage-Timeout` / idempotency into session options.
pub fn apply_query_headers(
    session: &mut SessionState,
    quorum: Option<&str>,
    timeout: Option<&str>,
    idempotency: Option<&str>,
) -> Result<(), &'static str> {
    if let Some(q) = quorum {
        session.query_options.quorum_write = Sourced::Session(q.to_string());
        session.query_options.quorum_read = Sourced::Session(q.to_string());
    }
    if let Some(t) = timeout {
        if let Ok(secs) = t.parse::<u64>() {
            session.query_options.timeout = Sourced::Session(std::time::Duration::from_secs(secs));
        }
    }
    if let Some(raw) = idempotency {
        session.query_options.idempotency =
            Some(spacestorage_types::IdempotencyToken::parse_hex(raw).map_err(|_| {
                "idempotency_token"
            })?);
    }
    Ok(())
}

pub fn put_object_bytes(
    session: &mut SessionState,
    bucket: &str,
    key: &str,
    body: Vec<u8>,
) -> S3Reply {
    put_object_with_meta(session, bucket, key, body, ObjectMeta::default())
}

pub async fn put_object_with_meta_async(
    session: &mut SessionState,
    bucket: &str,
    key: &str,
    body: Vec<u8>,
    mut meta: ObjectMeta,
) -> S3Reply {
    if let Err(e) = session.require_grant(Verb::WRITE) {
        return e;
    }
    if !session.namespace_bound {
        return S3Reply::Error {
            code: "AccessDenied".into(),
            message: "UnboundCredential".into(),
        };
    }
    let limits = session.limit_services.limits();
    if let Err(e) = limits.check_key(key.len() as u64) {
        return S3Reply::Error {
            code: "limit_exceeded".into(),
            message: e.to_string(),
        };
    }
    if let Err(e) = limits.check_value(body.len() as u64) {
        return S3Reply::Error {
            code: "limit_exceeded".into(),
            message: e.to_string(),
        };
    }
    if !session.bucket_exists(bucket) {
        if let Err(e) = session.ensure_bucket_if_missing(bucket, None).await {
            return e;
        }
    }
    if meta.etag.is_empty() {
        meta.etag = single_part_etag(&body);
    }
    if meta.last_modified == 0 {
        meta.last_modified = crate::sigv4::now_unix();
    }
    let stored = meta::store_value(&meta, &body);
    match session
        .run_query_async(LogicalRequest::Object {
            container: bucket.into(),
            key: key.into(),
            bytes: stored,
        })
        .await
    {
        Ok(_) => {
            let mut headers = vec![("ETag".into(), meta.etag.clone())];
            headers.extend(session.applied_quorum_headers());
            S3Reply::OkHeaders(headers)
        }
        Err(e) => e,
    }
}

pub fn put_object_with_meta(
    session: &mut SessionState,
    bucket: &str,
    key: &str,
    body: Vec<u8>,
    mut meta: ObjectMeta,
) -> S3Reply {
    if let Err(e) = session.require_grant(Verb::WRITE) {
        return e;
    }
    if !session.namespace_bound {
        return S3Reply::Error {
            code: "AccessDenied".into(),
            message: "UnboundCredential".into(),
        };
    }
    let limits = session.limit_services.limits();
    if let Err(e) = limits.check_key(key.len() as u64) {
        return S3Reply::Error {
            code: "limit_exceeded".into(),
            message: e.to_string(),
        };
    }
    if let Err(e) = limits.check_value(body.len() as u64) {
        return S3Reply::Error {
            code: "limit_exceeded".into(),
            message: e.to_string(),
        };
    }
    if !session.bucket_exists(bucket) {
        if let Err(e) = session.ensure_bucket_sync(bucket, None) {
            return e;
        }
    }
    if meta.etag.is_empty() {
        meta.etag = single_part_etag(&body);
    }
    if meta.last_modified == 0 {
        meta.last_modified = crate::sigv4::now_unix();
    }
    let stored = meta::store_value(&meta, &body);
    match session.exec_async(LogicalRequest::Object {
        container: bucket.into(),
        key: key.into(),
        bytes: stored,
    }) {
        Ok(_) => {
            let mut headers = vec![("ETag".into(), meta.etag.clone())];
            headers.extend(session.applied_quorum_headers());
            S3Reply::OkHeaders(headers)
        }
        Err(e) => e,
    }
}

/// `x-amz-acl` and `x-amz-grant-*` are ignored. They do not widen authz or
/// cross-namespace visibility; canned ACL subresources stay MustNot (T079).

pub async fn stage_object_chunk_async(
    session: &mut SessionState,
    bucket: &str,
    staging: &str,
    index: u32,
    bytes: Vec<u8>,
) -> Result<(), S3Reply> {
    if bytes.len() > crate::stream::CHUNK_WINDOW {
        return Err(S3Reply::Error {
            code: "InternalError".into(),
            message: "chunk exceeds pump window".into(),
        });
    }
    if !session.bucket_exists(bucket) {
        session.ensure_bucket_if_missing(bucket, None).await?;
    }
    let stored = meta::store_value(&ObjectMeta::default(), &bytes);
    session
        .run_query_async(LogicalRequest::Object {
            container: bucket.into(),
            key: crate::stream::chunk_object_key(staging, index),
            bytes: stored,
        })
        .await
        .map(|_| ())
}

pub fn stage_object_chunk(
    session: &mut SessionState,
    bucket: &str,
    staging: &str,
    index: u32,
    bytes: Vec<u8>,
) -> Result<(), S3Reply> {
    if bytes.len() > crate::stream::CHUNK_WINDOW {
        return Err(S3Reply::Error {
            code: "InternalError".into(),
            message: "chunk exceeds pump window".into(),
        });
    }
    if !session.bucket_exists(bucket) {
        session.ensure_bucket_sync(bucket, None)?;
    }
    let stored = meta::store_value(&ObjectMeta::default(), &bytes);
    session
        .exec_async(LogicalRequest::Object {
            container: bucket.into(),
            key: crate::stream::chunk_object_key(staging, index),
            bytes: stored,
        })
        .map(|_| ())
}

pub fn abort_staged_chunks(session: &mut SessionState, bucket: &str, staging: &str, count: u32) {
    for index in 0..count {
        let _ = session.exec_async(LogicalRequest::Mutate {
            container: bucket.into(),
            op: "delete".into(),
            sql: crate::stream::chunk_object_key(staging, index),
        });
    }
}

pub async fn abort_staged_chunks_async(
    session: &mut SessionState,
    bucket: &str,
    staging: &str,
    count: u32,
) {
    for index in 0..count {
        let _ = session
            .run_query_async(LogicalRequest::Mutate {
                container: bucket.into(),
                op: "delete".into(),
                sql: crate::stream::chunk_object_key(staging, index),
            })
            .await;
    }
}

pub fn commit_staged_object(
    session: &mut SessionState,
    bucket: &str,
    key: &str,
    meta: ObjectMeta,
    staging: &str,
    total: u64,
    window: usize,
    chunks: u32,
) -> S3Reply {
    if let Err(e) = session.limit_services.limits().check_value(total) {
        abort_staged_chunks(session, bucket, staging, chunks);
        return S3Reply::Error {
            code: "limit_exceeded".into(),
            message: e.to_string(),
        };
    }
    if let Err(e) = session.limit_services.limits().check_key(key.len() as u64) {
        abort_staged_chunks(session, bucket, staging, chunks);
        return S3Reply::Error {
            code: "limit_exceeded".into(),
            message: e.to_string(),
        };
    }
    let previous = load_stored(session, bucket, key);
    let manifest = crate::stream::encode_manifest(staging, total, window, chunks);
    let reply = put_object_with_meta(session, bucket, key, manifest, meta);
    if !matches!(
        reply,
        S3Reply::Ok | S3Reply::OkHeaders(_) | S3Reply::NoContent
    ) {
        abort_staged_chunks(session, bucket, staging, chunks);
        return reply;
    }
    if let Some((_, old_body)) = previous {
        if let Some((old_staging, _, _, old_chunks)) = crate::stream::parse_manifest(&old_body) {
            if old_staging != staging {
                abort_staged_chunks(session, bucket, &old_staging, old_chunks);
            }
        }
    }
    reply
}

pub async fn commit_staged_object_async(
    session: &mut SessionState,
    bucket: &str,
    key: &str,
    meta: ObjectMeta,
    staging: &str,
    total: u64,
    window: usize,
    chunks: u32,
) -> S3Reply {
    if let Err(e) = session.limit_services.limits().check_value(total) {
        abort_staged_chunks_async(session, bucket, staging, chunks).await;
        return S3Reply::Error {
            code: "limit_exceeded".into(),
            message: e.to_string(),
        };
    }
    if let Err(e) = session.limit_services.limits().check_key(key.len() as u64) {
        abort_staged_chunks_async(session, bucket, staging, chunks).await;
        return S3Reply::Error {
            code: "limit_exceeded".into(),
            message: e.to_string(),
        };
    }
    let previous = load_stored_async(session, bucket, key).await;
    let manifest = crate::stream::encode_manifest(staging, total, window, chunks);
    let reply = put_object_with_meta_async(session, bucket, key, manifest, meta).await;
    if !matches!(
        reply,
        S3Reply::Ok | S3Reply::OkHeaders(_) | S3Reply::NoContent
    ) {
        abort_staged_chunks_async(session, bucket, staging, chunks).await;
        return reply;
    }
    if let Some((_, old_body)) = previous {
        if let Some((old_staging, _, _, old_chunks)) = crate::stream::parse_manifest(&old_body) {
            if old_staging != staging {
                abort_staged_chunks_async(session, bucket, &old_staging, old_chunks).await;
            }
        }
    }
    reply
}

pub fn read_staged_chunk(
    session: &mut SessionState,
    bucket: &str,
    staging: &str,
    index: u32,
) -> Result<Vec<u8>, S3Reply> {
    match session.exec(LogicalRequest::Point {
        container: bucket.into(),
        key: crate::stream::chunk_object_key(staging, index),
    }) {
        Ok(r) if r.rows.is_empty() => Err(S3Reply::Error {
            code: "InternalError".into(),
            message: format!("missing chunk {index}"),
        }),
        Ok(r) => {
            let raw = r.rows[0]
                .get(1)
                .and_then(|x| x.as_ref())
                .map(|s| s.as_bytes().to_vec())
                .unwrap_or_default();
            let (_, body) = meta::load_value(&raw);
            Ok(body)
        }
        Err(e) => Err(e),
    }
}

pub async fn read_staged_chunk_async(
    session: &mut SessionState,
    bucket: &str,
    staging: &str,
    index: u32,
) -> Result<Vec<u8>, S3Reply> {
    match session
        .run_query_async(LogicalRequest::Point {
            container: bucket.into(),
            key: crate::stream::chunk_object_key(staging, index),
        })
        .await
    {
        Ok(r) if r.rows.is_empty() => Err(S3Reply::Error {
            code: "InternalError".into(),
            message: format!("missing chunk {index}"),
        }),
        Ok(r) => {
            let raw = r.rows[0]
                .get(1)
                .and_then(|x| x.as_ref())
                .map(|s| s.as_bytes().to_vec())
                .unwrap_or_default();
            let (_, body) = meta::load_value(&raw);
            Ok(body)
        }
        Err(e) => Err(e),
    }
}

/// Raw stored object read (metadata envelope + decoded body) exposed through the
/// `object_layer` facade so non-S3 dialects (WebDAV `PROPPATCH` dead properties,
/// live `getcontenttype`/`creationdate`) can inspect the same envelope S3 writes
/// (022 R2/R10).
pub fn read_stored_object(
    session: &mut SessionState,
    bucket: &str,
    key: &str,
) -> Option<(ObjectMeta, Vec<u8>)> {
    load_stored(session, bucket, key)
}

pub async fn read_stored_object_async(
    session: &mut SessionState,
    bucket: &str,
    key: &str,
) -> Option<(ObjectMeta, Vec<u8>)> {
    load_stored_async(session, bucket, key).await
}

fn load_stored(session: &mut SessionState, bucket: &str, key: &str) -> Option<(ObjectMeta, Vec<u8>)> {
    let raw = session
        .exec(LogicalRequest::Point {
            container: bucket.into(),
            key: key.into(),
        })
        .ok()?;
    decode_stored_row(&raw)
}

async fn load_stored_async(
    session: &mut SessionState,
    bucket: &str,
    key: &str,
) -> Option<(ObjectMeta, Vec<u8>)> {
    if session.commit.is_some() {
        require_read_quorum_async(session, bucket).await.ok()?;
    }
    let raw = session
        .run_query_async(LogicalRequest::Point {
            container: bucket.into(),
            key: key.into(),
        })
        .await
        .ok()?;
    decode_stored_row(&raw)
}

fn decode_stored_row(raw: &QueryResult) -> Option<(ObjectMeta, Vec<u8>)> {
    if raw.rows.is_empty() {
        return None;
    }
    let bytes = raw.rows[0]
        .get(1)
        .and_then(|x| x.as_ref())
        .map(|s| s.as_bytes().to_vec())
        .unwrap_or_default();
    Some(meta::load_value(&bytes))
}

fn etag_matches(stored: &str, presented: &str) -> bool {
    let norm = |s: &str| s.trim().trim_matches('"').to_string();
    norm(stored).eq_ignore_ascii_case(&norm(presented))
}

fn bucket_has_multipart_uploads(session: &mut SessionState, bucket: &str) -> Result<bool, S3Reply> {
    if session
        .multipart
        .read()
        .expect("multipart")
        .bucket_has_upload(bucket, &session.namespace)
    {
        return Ok(true);
    }
    bucket_has_persisted_upload(session, bucket)
}

async fn bucket_has_multipart_uploads_async(
    session: &mut SessionState,
    bucket: &str,
) -> Result<bool, S3Reply> {
    if session
        .multipart
        .read()
        .expect("multipart")
        .bucket_has_upload(bucket, &session.namespace)
    {
        return Ok(true);
    }
    bucket_has_persisted_upload_async(session, bucket).await
}

fn bucket_has_persisted_upload(session: &mut SessionState, bucket: &str) -> Result<bool, S3Reply> {
    let mut cursor: Option<String> = None;
    loop {
        let (page, next) = match list_keys_page_from_catalog(
            session,
            UPLOAD_CONTAINER,
            "m/",
            cursor.as_deref(),
            UPLOAD_KEY_PAGE,
        ) {
            Ok(page) => page,
            Err(S3Reply::Error { code, .. }) if code == "NoSuchBucket" => return Ok(false),
            Err(e) => return Err(e),
        };
        for key in page {
            let Some(upload_id) = key.strip_prefix("m/") else {
                continue;
            };
            if session
                .multipart
                .read()
                .expect("multipart")
                .contains(upload_id)
            {
                continue;
            }
            let r = session.exec(LogicalRequest::Point {
                container: UPLOAD_CONTAINER.into(),
                key: format!("m/{upload_id}"),
            })?;
            let raw = r
                .rows
                .first()
                .and_then(|row| row.get(1))
                .and_then(|x| x.clone())
                .unwrap_or_default()
                .into_bytes();
            let (_, meta_body) = meta::load_value(&raw);
            let Some((_, namespace, upload_bucket, _)) =
                MultipartRegistry::decode_meta_fields(&meta_body)
            else {
                continue;
            };
            if upload_bucket == bucket && namespace == session.namespace {
                return Ok(true);
            }
        }
        if next.is_none() {
            break;
        }
        cursor = next;
    }
    Ok(false)
}

async fn bucket_has_persisted_upload_async(
    session: &mut SessionState,
    bucket: &str,
) -> Result<bool, S3Reply> {
    let mut cursor: Option<String> = None;
    loop {
        let (page, next) = match list_keys_page_from_catalog(
            session,
            UPLOAD_CONTAINER,
            "m/",
            cursor.as_deref(),
            UPLOAD_KEY_PAGE,
        ) {
            Ok(page) => page,
            Err(S3Reply::Error { code, .. }) if code == "NoSuchBucket" => return Ok(false),
            Err(e) => return Err(e),
        };
        for key in page {
            let Some(upload_id) = key.strip_prefix("m/") else {
                continue;
            };
            if session
                .multipart
                .read()
                .expect("multipart")
                .contains(upload_id)
            {
                continue;
            }
            let r = session
                .run_query_async(LogicalRequest::Point {
                    container: UPLOAD_CONTAINER.into(),
                    key: format!("m/{upload_id}"),
                })
                .await?;
            let raw = r
                .rows
                .first()
                .and_then(|row| row.get(1))
                .and_then(|x| x.clone())
                .unwrap_or_default()
                .into_bytes();
            let (_, meta_body) = meta::load_value(&raw);
            let Some((_, namespace, upload_bucket, _)) =
                MultipartRegistry::decode_meta_fields(&meta_body)
            else {
                continue;
            };
            if upload_bucket == bucket && namespace == session.namespace {
                return Ok(true);
            }
        }
        if next.is_none() {
            break;
        }
        cursor = next;
    }
    Ok(false)
}

fn decode_persisted_upload_for_bucket(
    session: &SessionState,
    bucket: &str,
    upload_id: &str,
    raw: Vec<u8>,
) -> Option<(String, String, String)> {
    if session
        .multipart
        .read()
        .expect("multipart")
        .contains(upload_id)
    {
        return None;
    }
    let (_, meta_body) = meta::load_value(&raw);
    let (id, namespace, upload_bucket, object_key) =
        MultipartRegistry::decode_meta_fields(&meta_body)?;
    if upload_bucket != bucket || namespace != session.namespace {
        return None;
    }
    Some((object_key, id, String::new()))
}

fn multipart_upload_after_marker(
    row: &(String, String, String),
    key_marker: &str,
    upload_id_marker: &str,
) -> bool {
    match row.0.as_str().cmp(key_marker) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => row.1.as_str() > upload_id_marker,
    }
}

fn heap_offer_multipart(
    heap: &mut BinaryHeap<(String, String, String)>,
    row: (String, String, String),
    prefix: &str,
    max_uploads: usize,
    has_marker: bool,
    key_marker: &str,
    upload_id_marker: &str,
) {
    if !prefix.is_empty() && !row.0.starts_with(prefix) {
        return;
    }
    if has_marker && !multipart_upload_after_marker(&row, key_marker, upload_id_marker) {
        return;
    }
    heap.push(row);
    if heap.len() > max_uploads + 1 {
        heap.pop();
    }
}

fn visit_persisted_bucket_uploads(
    session: &mut SessionState,
    bucket: &str,
    mut visit: impl FnMut((String, String, String)) -> Result<(), S3Reply>,
) -> Result<(), S3Reply> {
    let mut cursor: Option<String> = None;
    loop {
        let (page, next) = match list_keys_page_from_catalog(
            session,
            UPLOAD_CONTAINER,
            "m/",
            cursor.as_deref(),
            UPLOAD_KEY_PAGE,
        ) {
            Ok(page) => page,
            Err(S3Reply::Error { code, .. }) if code == "NoSuchBucket" => return Ok(()),
            Err(e) => return Err(e),
        };
        for key in page {
            let Some(upload_id) = key.strip_prefix("m/") else {
                continue;
            };
            let r = session.exec(LogicalRequest::Point {
                container: UPLOAD_CONTAINER.into(),
                key: format!("m/{upload_id}"),
            })?;
            let raw = r
                .rows
                .first()
                .and_then(|row| row.get(1))
                .and_then(|x| x.clone())
                .unwrap_or_default()
                .into_bytes();
            if let Some(row) = decode_persisted_upload_for_bucket(session, bucket, upload_id, raw)
            {
                visit(row)?;
            }
        }
        if next.is_none() {
            break;
        }
        cursor = next;
    }
    Ok(())
}

async fn visit_persisted_bucket_uploads_async(
    session: &mut SessionState,
    bucket: &str,
    mut visit: impl FnMut((String, String, String)) -> Result<(), S3Reply>,
) -> Result<(), S3Reply> {
    let mut cursor: Option<String> = None;
    loop {
        let (page, next) = match list_keys_page_from_catalog(
            session,
            UPLOAD_CONTAINER,
            "m/",
            cursor.as_deref(),
            UPLOAD_KEY_PAGE,
        ) {
            Ok(page) => page,
            Err(S3Reply::Error { code, .. }) if code == "NoSuchBucket" => return Ok(()),
            Err(e) => return Err(e),
        };
        for key in page {
            let Some(upload_id) = key.strip_prefix("m/") else {
                continue;
            };
            let r = session
                .run_query_async(LogicalRequest::Point {
                    container: UPLOAD_CONTAINER.into(),
                    key: format!("m/{upload_id}"),
                })
                .await?;
            let raw = r
                .rows
                .first()
                .and_then(|row| row.get(1))
                .and_then(|x| x.clone())
                .unwrap_or_default()
                .into_bytes();
            if let Some(row) = decode_persisted_upload_for_bucket(session, bucket, upload_id, raw)
            {
                visit(row)?;
            }
        }
        if next.is_none() {
            break;
        }
        cursor = next;
    }
    Ok(())
}

fn collect_multipart_upload_page(
    session: &mut SessionState,
    bucket: &str,
    prefix: &str,
    max_uploads: usize,
    key_marker: &str,
    upload_id_marker: &str,
) -> Result<(Vec<(String, String, String)>, bool, Option<String>, Option<String>), S3Reply> {
    let has_marker = !(key_marker.is_empty() && upload_id_marker.is_empty());
    let mut heap = BinaryHeap::new();
    session
        .multipart
        .read()
        .expect("multipart")
        .for_each_for_bucket(bucket, &session.namespace, |row| {
            heap_offer_multipart(
                &mut heap,
                row,
                prefix,
                max_uploads,
                has_marker,
                key_marker,
                upload_id_marker,
            );
        });
    visit_persisted_bucket_uploads(session, bucket, |row| {
        heap_offer_multipart(
            &mut heap,
            row,
            prefix,
            max_uploads,
            has_marker,
            key_marker,
            upload_id_marker,
        );
        Ok(())
    })?;
    let mut items: Vec<_> = heap.into_iter().collect();
    items.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    if items.len() > max_uploads {
        let _lookahead = items.pop().expect("page len");
        let (next_key, next_id) = {
            let last = items
                .last()
                .expect("truncated page retains max_uploads returned rows");
            (last.0.clone(), last.1.clone())
        };
        Ok((items, true, Some(next_key), Some(next_id)))
    } else {
        Ok((items, false, None, None))
    }
}

async fn collect_multipart_upload_page_async(
    session: &mut SessionState,
    bucket: &str,
    prefix: &str,
    max_uploads: usize,
    key_marker: &str,
    upload_id_marker: &str,
) -> Result<(Vec<(String, String, String)>, bool, Option<String>, Option<String>), S3Reply> {
    let has_marker = !(key_marker.is_empty() && upload_id_marker.is_empty());
    let mut heap = BinaryHeap::new();
    session
        .multipart
        .read()
        .expect("multipart")
        .for_each_for_bucket(bucket, &session.namespace, |row| {
            heap_offer_multipart(
                &mut heap,
                row,
                prefix,
                max_uploads,
                has_marker,
                key_marker,
                upload_id_marker,
            );
        });
    visit_persisted_bucket_uploads_async(session, bucket, |row| {
        heap_offer_multipart(
            &mut heap,
            row,
            prefix,
            max_uploads,
            has_marker,
            key_marker,
            upload_id_marker,
        );
        Ok(())
    })
    .await?;
    let mut items: Vec<_> = heap.into_iter().collect();
    items.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    if items.len() > max_uploads {
        let _lookahead = items.pop().expect("page len");
        let (next_key, next_id) = {
            let last = items
                .last()
                .expect("truncated page retains max_uploads returned rows");
            (last.0.clone(), last.1.clone())
        };
        Ok((items, true, Some(next_key), Some(next_id)))
    } else {
        Ok((items, false, None, None))
    }
}

const UPLOAD_CONTAINER: &str = "__s3_uploads";
const UPLOAD_KEY_PAGE: usize = 256;

/// Refuse client HTTP routes that name a hidden system container. Internal
/// `object_layer` / lock-store paths must keep using `dispatch*` without this gate.
pub fn refuse_client_hidden_bucket_http(bucket: &str) -> Option<S3Reply> {
    client_hidden_bucket_refusal(bucket).map(|(code, message)| S3Reply::Error {
        code: code.into(),
        message,
    })
}

fn copy_source_bucket(copy_source: &str) -> Option<&str> {
    let trimmed = copy_source.trim().trim_start_matches('/');
    trimmed.split_once('/').map(|(bucket, _)| bucket)
}

/// Refuse client `CopyObject` / `UploadPartCopy` when `x-amz-copy-source` names a
/// hidden system container bucket (including ListBuckets `x--<hex>` escape).
pub fn refuse_client_hidden_copy_source_http(copy_source: &str) -> Option<S3Reply> {
    let src_bucket = copy_source_bucket(copy_source)?;
    refuse_client_hidden_bucket_http(src_bucket)
}

fn require_read_quorum(session: &SessionState, container: &str) -> Result<(), S3Reply> {
    use spacestorage_commit::QuorumLevel;

    let level_str = session.query_options.quorum_read.value();
    let Some(level) = QuorumLevel::parse(level_str) else {
        return Ok(());
    };
    if matches!(level, QuorumLevel::One | QuorumLevel::LocalOne) {
        return Ok(());
    }
    if let Some(commit) = &session.commit {
        // Reads may still consult replica_view; request-path writes never
        // `block_on` (`030` T122). Keep this helper off the write path.
        let view = match block_commit(
            commit.replica_view(&session.namespace, container),
        ) {
            Ok(view) => view,
            Err(error) => {
                return Err(map_commit_error(error));
            }
        };
        if view.level_read(Some(level)).is_err() {
            return Err(S3Reply::Error {
                code: "QuorumUnsatisfiable".into(),
                message: format!("quorum_unsatisfiable:{level_str}"),
            });
        }
    } else if level.required_acks(1) > 1 {
        return Err(S3Reply::Error {
            code: "QuorumUnsatisfiable".into(),
            message: format!("quorum_unsatisfiable:{level_str}"),
        });
    }
    Ok(())
}

async fn require_read_quorum_async(
    session: &SessionState,
    container: &str,
) -> Result<(), S3Reply> {
    use spacestorage_commit::QuorumLevel;

    let level_str = session.query_options.quorum_read.value();
    let Some(level) = QuorumLevel::parse(level_str) else {
        return Ok(());
    };
    if matches!(level, QuorumLevel::One | QuorumLevel::LocalOne) {
        return Ok(());
    }
    if let Some(commit) = &session.commit {
        let view = commit
            .replica_view(&session.namespace, container)
            .await
            .map_err(map_commit_error)?;
        if view.level_read(Some(level)).is_err() {
            return Err(S3Reply::Error {
                code: "QuorumUnsatisfiable".into(),
                message: format!("quorum_unsatisfiable:{level_str}"),
            });
        }
    } else if level.required_acks(1) > 1 {
        return Err(S3Reply::Error {
            code: "QuorumUnsatisfiable".into(),
            message: format!("quorum_unsatisfiable:{level_str}"),
        });
    }
    Ok(())
}

fn block_commit<T>(future: impl std::future::Future<Output = T>) -> T {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        tokio::task::block_in_place(|| handle.block_on(future))
    } else {
        panic!("commit service requires a Tokio runtime");
    }
}

fn map_commit_error(error: spacestorage_commit::CommitError) -> S3Reply {
    use spacestorage_commit::CommitError;
    match error {
        CommitError::QuorumUnsatisfiable { .. } => S3Reply::Error {
            code: "QuorumUnsatisfiable".into(),
            message: error.to_string(),
        },
        CommitError::ContainerNotFound | CommitError::ContainerNotCommitted => S3Reply::Error {
            code: "NoSuchBucket".into(),
            message: error.to_string(),
        },
        other => S3Reply::Error {
            code: "InternalError".into(),
            message: other.to_string(),
        },
    }
}

fn piece_count(size: u64) -> u32 {
    if size == 0 {
        0
    } else {
        size.div_ceil(crate::stream::CHUNK_WINDOW as u64) as u32
    }
}

fn part_piece_key(upload_id: &str, part_number: u32, index: u32) -> String {
    format!("p/{upload_id}/{part_number:08}/{index:08}")
}

/// Registry meta only. Part bodies are already stored as chunk pieces.
/// Success means the durable registry write committed (T096).
fn persist_upload(session: &mut SessionState, upload_id: &str) -> Result<(), S3Reply> {
    let snapshot = {
        let mp = session.multipart.read().expect("multipart");
        mp.uploads_snapshot(upload_id)
    };
    let Some(upload) = snapshot else {
        return Err(S3Reply::Error {
            code: "NoSuchUpload".into(),
            message: upload_id.into(),
        });
    };
    session.ensure_bucket_sync(UPLOAD_CONTAINER, Some("ensure_object_collection"))?;
    let meta_bytes = meta::store_value(
        &ObjectMeta::default(),
        &crate::multipart::MultipartRegistry::encode_meta(upload_id, &upload),
    );
    session.exec_async(LogicalRequest::Object {
        container: UPLOAD_CONTAINER.into(),
        key: format!("m/{upload_id}"),
        bytes: meta_bytes,
    })?;
    Ok(())
}

async fn persist_upload_async(session: &mut SessionState, upload_id: &str) -> Result<(), S3Reply> {
    let snapshot = {
        let mp = session.multipart.read().expect("multipart");
        mp.uploads_snapshot(upload_id)
    };
    let Some(upload) = snapshot else {
        return Err(S3Reply::Error {
            code: "NoSuchUpload".into(),
            message: upload_id.into(),
        });
    };
    session
        .ensure_bucket_if_missing(UPLOAD_CONTAINER, Some("ensure_object_collection"))
        .await?;
    let meta_bytes = meta::store_value(
        &ObjectMeta::default(),
        &crate::multipart::MultipartRegistry::encode_meta(upload_id, &upload),
    );
    session
        .run_query_async(LogicalRequest::Object {
            container: UPLOAD_CONTAINER.into(),
            key: format!("m/{upload_id}"),
            bytes: meta_bytes,
        })
        .await?;
    Ok(())
}

/// One durable window of an `UploadPart`. Callers hash the part incrementally
/// and must not retain earlier windows.
pub struct OpenUploadPart {
    upload_id: String,
    part_number: u32,
    previous: Vec<crate::multipart::PartRecord>,
    old_size: Option<u64>,
}

pub fn open_upload_part(
    session: &mut SessionState,
    upload_id: &str,
    part_number: u32,
) -> Result<OpenUploadPart, S3Reply> {
    if let Err(e) = session.require_grant(Verb::WRITE) {
        return Err(e);
    }
    match load_upload(session, upload_id)? {
        true => {}
        false => {
            let known = session
                .multipart
                .read()
                .expect("multipart")
                .same_namespace(upload_id, &session.namespace);
            if !known {
                return Err(S3Reply::Error {
                    code: "NoSuchUpload".into(),
                    message: upload_id.into(),
                });
            }
        }
    }
    let (previous, old_size) = {
        let mut mp = session.multipart.write().expect("multipart");
        mp.expire_idle();
        let Some(upload) = mp.get_for(upload_id, &session.namespace) else {
            return Err(S3Reply::Error {
                code: "NoSuchUpload".into(),
                message: upload_id.into(),
            });
        };
        if upload.parts.len() >= session.multipart_max_parts as usize
            && !upload.parts.iter().any(|p| p.number == part_number)
        {
            return Err(S3Reply::Error {
                code: "InvalidRequest".into(),
                message: "max parts exceeded".into(),
            });
        }
        let old_size = upload
            .parts
            .iter()
            .find(|p| p.number == part_number)
            .map(|p| p.size);
        (upload.parts.clone(), old_size)
    };
    Ok(OpenUploadPart {
        upload_id: upload_id.to_string(),
        part_number,
        previous,
        old_size,
    })
}

pub async fn open_upload_part_async(
    session: &mut SessionState,
    upload_id: &str,
    part_number: u32,
) -> Result<OpenUploadPart, S3Reply> {
    if let Err(e) = session.require_grant(Verb::WRITE) {
        return Err(e);
    }
    match load_upload_async(session, upload_id).await? {
        true => {}
        false => {
            let known = session
                .multipart
                .read()
                .expect("multipart")
                .same_namespace(upload_id, &session.namespace);
            if !known {
                return Err(S3Reply::Error {
                    code: "NoSuchUpload".into(),
                    message: upload_id.into(),
                });
            }
        }
    }
    let (previous, old_size) = {
        let mut mp = session.multipart.write().expect("multipart");
        mp.expire_idle();
        let Some(upload) = mp.get_for(upload_id, &session.namespace) else {
            return Err(S3Reply::Error {
                code: "NoSuchUpload".into(),
                message: upload_id.into(),
            });
        };
        if upload.parts.len() >= session.multipart_max_parts as usize
            && !upload.parts.iter().any(|p| p.number == part_number)
        {
            return Err(S3Reply::Error {
                code: "InvalidRequest".into(),
                message: "max parts exceeded".into(),
            });
        }
        let old_size = upload
            .parts
            .iter()
            .find(|p| p.number == part_number)
            .map(|p| p.size);
        (upload.parts.clone(), old_size)
    };
    Ok(OpenUploadPart {
        upload_id: upload_id.to_string(),
        part_number,
        previous,
        old_size,
    })
}

pub fn append_upload_part_window(
    session: &mut SessionState,
    part: &OpenUploadPart,
    index: u32,
    window: Vec<u8>,
) -> Result<(), S3Reply> {
    if window.is_empty() {
        return Ok(());
    }
    if index == 0 {
        session.ensure_bucket_sync(UPLOAD_CONTAINER, Some("ensure_object_collection"))?;
    }
    let stored = meta::store_value(&ObjectMeta::default(), &window);
    session.exec_async(LogicalRequest::Object {
        container: UPLOAD_CONTAINER.into(),
        key: part_piece_key(&part.upload_id, part.part_number, index),
        bytes: stored,
    })?;
    Ok(())
}

pub async fn append_upload_part_window_async(
    session: &mut SessionState,
    part: &OpenUploadPart,
    index: u32,
    window: Vec<u8>,
) -> Result<(), S3Reply> {
    if window.is_empty() {
        return Ok(());
    }
    if index == 0 {
        session
            .ensure_bucket_if_missing(UPLOAD_CONTAINER, Some("ensure_object_collection"))
            .await?;
    }
    let stored = meta::store_value(&ObjectMeta::default(), &window);
    session
        .run_query_async(LogicalRequest::Object {
            container: UPLOAD_CONTAINER.into(),
            key: part_piece_key(&part.upload_id, part.part_number, index),
            bytes: stored,
        })
        .await?;
    Ok(())
}

pub fn finish_upload_part(
    session: &mut SessionState,
    part: OpenUploadPart,
    etag: String,
    size: u64,
) -> S3Reply {
    if let Some(old_size) = part.old_size {
        let new_n = piece_count(size);
        for index in new_n..piece_count(old_size) {
            let _ = session.exec_async(LogicalRequest::Mutate {
                container: UPLOAD_CONTAINER.into(),
                op: "delete".into(),
                sql: part_piece_key(&part.upload_id, part.part_number, index),
            });
        }
    }
    {
        let mut mp = session.multipart.write().expect("multipart");
        let Some(upload) = mp.get_for(&part.upload_id, &session.namespace) else {
            return S3Reply::Error {
                code: "NoSuchUpload".into(),
                message: part.upload_id,
            };
        };
        if let Some(existing) = upload
            .parts
            .iter_mut()
            .find(|p| p.number == part.part_number)
        {
            existing.etag = etag.clone();
            existing.size = size;
        } else {
            upload.parts.push(crate::multipart::PartRecord {
                number: part.part_number,
                etag: etag.clone(),
                size,
            });
        }
    }
    if let Err(e) = persist_upload(session, &part.upload_id) {
        if let Some(upload) = session
            .multipart
            .write()
            .expect("multipart")
            .get_for(&part.upload_id, &session.namespace)
        {
            upload.parts = part.previous;
        }
        return e;
    }
    S3Reply::OkHeaders(vec![("ETag".into(), etag)])
}

pub async fn finish_upload_part_async(
    session: &mut SessionState,
    part: OpenUploadPart,
    etag: String,
    size: u64,
) -> S3Reply {
    if let Some(old_size) = part.old_size {
        let new_n = piece_count(size);
        for index in new_n..piece_count(old_size) {
            let _ = session
                .run_query_async(LogicalRequest::Mutate {
                    container: UPLOAD_CONTAINER.into(),
                    op: "delete".into(),
                    sql: part_piece_key(&part.upload_id, part.part_number, index),
                })
                .await;
        }
    }
    {
        let mut mp = session.multipart.write().expect("multipart");
        let Some(upload) = mp.get_for(&part.upload_id, &session.namespace) else {
            return S3Reply::Error {
                code: "NoSuchUpload".into(),
                message: part.upload_id,
            };
        };
        if let Some(existing) = upload
            .parts
            .iter_mut()
            .find(|p| p.number == part.part_number)
        {
            existing.etag = etag.clone();
            existing.size = size;
        } else {
            upload.parts.push(crate::multipart::PartRecord {
                number: part.part_number,
                etag: etag.clone(),
                size,
            });
        }
    }
    if let Err(e) = persist_upload_async(session, &part.upload_id).await {
        if let Some(upload) = session
            .multipart
            .write()
            .expect("multipart")
            .get_for(&part.upload_id, &session.namespace)
        {
            upload.parts = part.previous;
        }
        return e;
    }
    S3Reply::OkHeaders(vec![("ETag".into(), etag)])
}

fn read_part_piece(
    session: &mut SessionState,
    upload_id: &str,
    part_number: u32,
    index: u32,
) -> Result<Vec<u8>, S3Reply> {
    match session.exec(LogicalRequest::Point {
        container: UPLOAD_CONTAINER.into(),
        key: part_piece_key(upload_id, part_number, index),
    }) {
        Ok(r) if r.rows.is_empty() => Err(S3Reply::Error {
            code: "InternalError".into(),
            message: format!("missing part {part_number} piece {index}"),
        }),
        Ok(r) => {
            let raw = r.rows[0]
                .get(1)
                .and_then(|x| x.as_ref())
                .map(|s| s.as_bytes().to_vec())
                .unwrap_or_default();
            let (_, body) = meta::load_value(&raw);
            Ok(body)
        }
        Err(e) => Err(e),
    }
}

async fn read_part_piece_async(
    session: &mut SessionState,
    upload_id: &str,
    part_number: u32,
    index: u32,
) -> Result<Vec<u8>, S3Reply> {
    match session
        .run_query_async(LogicalRequest::Point {
            container: UPLOAD_CONTAINER.into(),
            key: part_piece_key(upload_id, part_number, index),
        })
        .await
    {
        Ok(r) if r.rows.is_empty() => Err(S3Reply::Error {
            code: "InternalError".into(),
            message: format!("missing part {part_number} piece {index}"),
        }),
        Ok(r) => {
            let raw = r.rows[0]
                .get(1)
                .and_then(|x| x.as_ref())
                .map(|s| s.as_bytes().to_vec())
                .unwrap_or_default();
            let (_, body) = meta::load_value(&raw);
            Ok(body)
        }
        Err(e) => Err(e),
    }
}

/// Publish a completed object from stored part pieces. Objects larger than
/// `CHUNK_WINDOW` become a manifest of those pieces; smaller ones are one
/// window read from storage. Neither path keeps `PartRecord` bodies.
fn publish_completed_object(
    session: &mut SessionState,
    bucket: &str,
    key: &str,
    meta: ObjectMeta,
    upload_id: &str,
    parts: &[crate::multipart::PartRecord],
    total: u64,
) -> S3Reply {
    if total > crate::stream::CHUNK_WINDOW as u64 {
        let staging = uuid_simple();
        let mut index = 0u32;
        for part in parts {
            for ci in 0..piece_count(part.size) {
                let bytes = match read_part_piece(session, upload_id, part.number, ci) {
                    Ok(bytes) => bytes,
                    Err(e) => {
                        abort_staged_chunks(session, bucket, &staging, index);
                        return e;
                    }
                };
                if let Err(e) = stage_object_chunk(session, bucket, &staging, index, bytes) {
                    abort_staged_chunks(session, bucket, &staging, index);
                    return e;
                }
                index += 1;
            }
        }
        return commit_staged_object(
            session,
            bucket,
            key,
            meta,
            &staging,
            total,
            crate::stream::CHUNK_WINDOW,
            index,
        );
    }
    let mut assembled = Vec::new();
    for part in parts {
        for ci in 0..piece_count(part.size) {
            match read_part_piece(session, upload_id, part.number, ci) {
                Ok(bytes) => assembled.extend_from_slice(&bytes),
                Err(e) => return e,
            }
        }
    }
    put_object_with_meta(session, bucket, key, assembled, meta)
}

/// `Ok(true)` when the upload is in memory or was loaded from durable storage.
/// `Ok(false)` when the durable row is absent for this namespace.
/// Registry `Point` / listing errors fail closed (FR-009).
fn load_upload(session: &mut SessionState, upload_id: &str) -> Result<bool, S3Reply> {
    {
        let mp = session.multipart.read().expect("multipart");
        if mp.same_namespace(upload_id, &session.namespace) {
            return Ok(true);
        }
    }
    require_read_quorum(session, UPLOAD_CONTAINER)?;
    if !session.bucket_exists(UPLOAD_CONTAINER) {
        return Ok(false);
    }
    let r = session.exec(LogicalRequest::Point {
        container: UPLOAD_CONTAINER.into(),
        key: format!("m/{upload_id}"),
    })?;
    if r.rows.is_empty() {
        return Ok(false);
    }
    let meta = r.rows[0]
        .get(1)
        .and_then(|x| x.clone())
        .unwrap_or_default()
        .into_bytes();
    let (_, meta_body) = meta::load_value(&meta);
    let Some((id, upload)) = crate::multipart::MultipartRegistry::decode_meta(&meta_body) else {
        return Ok(false);
    };
    if upload.namespace != session.namespace {
        return Ok(false);
    }
    session
        .multipart
        .write()
        .expect("multipart")
        .insert_loaded(id, upload);
    Ok(true)
}

async fn load_upload_async(session: &mut SessionState, upload_id: &str) -> Result<bool, S3Reply> {
    {
        let mp = session.multipart.read().expect("multipart");
        if mp.same_namespace(upload_id, &session.namespace) {
            return Ok(true);
        }
    }
    require_read_quorum_async(session, UPLOAD_CONTAINER).await?;
    if !session.bucket_exists(UPLOAD_CONTAINER) {
        return Ok(false);
    }
    let r = session
        .run_query_async(LogicalRequest::Point {
            container: UPLOAD_CONTAINER.into(),
            key: format!("m/{upload_id}"),
        })
        .await?;
    if r.rows.is_empty() {
        return Ok(false);
    }
    let meta = r.rows[0]
        .get(1)
        .and_then(|x| x.clone())
        .unwrap_or_default()
        .into_bytes();
    let (_, meta_body) = meta::load_value(&meta);
    let Some((id, upload)) = crate::multipart::MultipartRegistry::decode_meta(&meta_body) else {
        return Ok(false);
    };
    if upload.namespace != session.namespace {
        return Ok(false);
    }
    session
        .multipart
        .write()
        .expect("multipart")
        .insert_loaded(id, upload);
    Ok(true)
}

fn delete_persisted_upload(
    session: &mut SessionState,
    upload_id: &str,
    parts: &[(u32, u64)],
) -> Result<(), S3Reply> {
    session.exec_async(LogicalRequest::Mutate {
        container: UPLOAD_CONTAINER.into(),
        op: "delete".into(),
        sql: format!("m/{upload_id}"),
    })?;
    for (n, size) in parts {
        for index in 0..piece_count(*size) {
            session.exec_async(LogicalRequest::Mutate {
                container: UPLOAD_CONTAINER.into(),
                op: "delete".into(),
                sql: part_piece_key(upload_id, *n, index),
            })?;
        }
    }
    Ok(())
}

async fn delete_persisted_upload_async(
    session: &mut SessionState,
    upload_id: &str,
    parts: &[(u32, u64)],
) -> Result<(), S3Reply> {
    session
        .run_query_async(LogicalRequest::Mutate {
            container: UPLOAD_CONTAINER.into(),
            op: "delete".into(),
            sql: format!("m/{upload_id}"),
        })
        .await?;
    for (n, size) in parts {
        for index in 0..piece_count(*size) {
            session
                .run_query_async(LogicalRequest::Mutate {
                    container: UPLOAD_CONTAINER.into(),
                    op: "delete".into(),
                    sql: part_piece_key(upload_id, *n, index),
                })
                .await?;
        }
    }
    Ok(())
}

pub fn upload_part_bytes(
    session: &mut SessionState,
    upload_id: &str,
    part_number: u32,
    body: Vec<u8>,
) -> S3Reply {
    if let Err(e) = session.require_grant(Verb::WRITE) {
        return e;
    }
    match load_upload(session, upload_id) {
        Ok(true) => {}
        Ok(false) => {
            let known = session
                .multipart
                .read()
                .expect("multipart")
                .same_namespace(upload_id, &session.namespace);
            if !known {
                return S3Reply::Error {
                    code: "NoSuchUpload".into(),
                    message: upload_id.into(),
                };
            }
        }
        Err(e) => return e,
    }
    let etag = single_part_etag(&body);
    let size = body.len() as u64;
    let previous = {
        let mut mp = session.multipart.write().expect("multipart");
        mp.expire_idle();
        let Some(upload) = mp.get_for(upload_id, &session.namespace) else {
            return S3Reply::Error {
                code: "NoSuchUpload".into(),
                message: upload_id.into(),
            };
        };
        if upload.parts.len() >= session.multipart_max_parts as usize
            && !upload.parts.iter().any(|p| p.number == part_number)
        {
            return S3Reply::Error {
                code: "InvalidRequest".into(),
                message: "max parts exceeded".into(),
            };
        }
        let old_size = upload
            .parts
            .iter()
            .find(|p| p.number == part_number)
            .map(|p| p.size);
        (upload.parts.clone(), old_size)
    };
    let mut off = 0;
    let mut index = 0u32;
    while off < body.len() {
        let end = (off + crate::stream::CHUNK_WINDOW).min(body.len());
        if let Err(e) = append_upload_part_window(
            session,
            &OpenUploadPart {
                upload_id: upload_id.to_string(),
                part_number,
                previous: previous.0.clone(),
                old_size: previous.1,
            },
            index,
            body[off..end].to_vec(),
        ) {
            return e;
        }
        index += 1;
        off = end;
    }
    finish_upload_part(
        session,
        OpenUploadPart {
            upload_id: upload_id.to_string(),
            part_number,
            previous: previous.0,
            old_size: previous.1,
        },
        etag,
        size,
    )
}

pub async fn upload_part_bytes_async(
    session: &mut SessionState,
    upload_id: &str,
    part_number: u32,
    body: Vec<u8>,
) -> S3Reply {
    if let Err(e) = session.require_grant(Verb::WRITE) {
        return e;
    }
    match load_upload_async(session, upload_id).await {
        Ok(true) => {}
        Ok(false) => {
            let known = session
                .multipart
                .read()
                .expect("multipart")
                .same_namespace(upload_id, &session.namespace);
            if !known {
                return S3Reply::Error {
                    code: "NoSuchUpload".into(),
                    message: upload_id.into(),
                };
            }
        }
        Err(e) => return e,
    }
    let etag = single_part_etag(&body);
    let size = body.len() as u64;
    let previous = {
        let mut mp = session.multipart.write().expect("multipart");
        mp.expire_idle();
        let Some(upload) = mp.get_for(upload_id, &session.namespace) else {
            return S3Reply::Error {
                code: "NoSuchUpload".into(),
                message: upload_id.into(),
            };
        };
        if upload.parts.len() >= session.multipart_max_parts as usize
            && !upload.parts.iter().any(|p| p.number == part_number)
        {
            return S3Reply::Error {
                code: "InvalidRequest".into(),
                message: "max parts exceeded".into(),
            };
        }
        let old_size = upload
            .parts
            .iter()
            .find(|p| p.number == part_number)
            .map(|p| p.size);
        (upload.parts.clone(), old_size)
    };
    let mut off = 0;
    let mut index = 0u32;
    while off < body.len() {
        let end = (off + crate::stream::CHUNK_WINDOW).min(body.len());
        if let Err(e) = append_upload_part_window_async(
            session,
            &OpenUploadPart {
                upload_id: upload_id.to_string(),
                part_number,
                previous: previous.0.clone(),
                old_size: previous.1,
            },
            index,
            body[off..end].to_vec(),
        )
        .await
        {
            return e;
        }
        index += 1;
        off = end;
    }
    finish_upload_part_async(
        session,
        OpenUploadPart {
            upload_id: upload_id.to_string(),
            part_number,
            previous: previous.0,
            old_size: previous.1,
        },
        etag,
        size,
    )
    .await
}

/// Prefix listing over the container row map, exposed through the `object_layer`
/// facade (022 R2). Hidden `\0`-prefixed control keys are excluded.
pub fn list_keys(
    session: &SessionState,
    bucket: &str,
    prefix: &str,
) -> Result<Vec<String>, S3Reply> {
    let keys = session.user_keys(bucket)?;
    Ok(keys
        .into_iter()
        .filter(|k| prefix.is_empty() || k.starts_with(prefix))
        .collect())
}

pub async fn list_keys_async(
    session: &SessionState,
    bucket: &str,
    prefix: &str,
) -> Result<Vec<String>, S3Reply> {
    let (page, _) =
        list_keys_page_async(session, bucket, prefix, None, usize::MAX).await?;
    Ok(page)
}

fn common_prefix_for(key: &str, prefix: &str, delimiter: &str) -> Option<String> {
    if delimiter.is_empty() {
        return None;
    }
    let rest = key.strip_prefix(prefix).unwrap_or(key);
    let idx = rest.find(delimiter)?;
    Some(format!("{prefix}{}{delimiter}", &rest[..idx]))
}

fn next_visible_key(
    session: &SessionState,
    bucket: &str,
    prefix: &str,
    after: Option<&str>,
) -> Result<Option<String>, S3Reply> {
    let (keys, _) = list_keys_page_from_catalog(session, bucket, prefix, after, 1)?;
    Ok(keys.into_iter().next())
}

/// One delimiter LIST page. `max_keys` counts returned keys plus common
/// prefixes. A common prefix consumes every following key in that group so the
/// continuation token resumes after the group and cannot repeat the prefix.
/// Keys are walked one at a time; the full matching set is not retained
/// (`INV-006`).
fn delimited_listing_names(
    session: &SessionState,
    bucket: &str,
    prefix: &str,
    delimiter: &str,
    start_after: Option<&str>,
    max_keys: usize,
) -> Result<(Vec<(String, bool)>, Option<String>), S3Reply> {
    let max_keys = max_keys.max(1);
    let mut cursor = start_after.map(str::to_string);
    let mut pending: Option<String> = None;
    let mut out: Vec<(String, bool)> = Vec::new();
    let mut last_consumed: Option<String> = None;
    while out.len() < max_keys {
        let key = if let Some(ready) = pending.take() {
            ready
        } else {
            match next_visible_key(session, bucket, prefix, cursor.as_deref())? {
                Some(key) => key,
                None => break,
            }
        };
        cursor = Some(key.clone());
        last_consumed = Some(key.clone());
        if let Some(group) = common_prefix_for(&key, prefix, delimiter) {
            loop {
                match next_visible_key(session, bucket, prefix, cursor.as_deref())? {
                    Some(next)
                        if common_prefix_for(&next, prefix, delimiter).as_deref()
                            == Some(group.as_str()) =>
                    {
                        cursor = Some(next.clone());
                        last_consumed = Some(next);
                    }
                    Some(next) => {
                        pending = Some(next);
                        break;
                    }
                    None => break,
                }
            }
            out.push((group, true));
        } else {
            out.push((key, false));
        }
    }
    let truncated = if out.len() < max_keys {
        false
    } else if pending.is_some() {
        true
    } else {
        next_visible_key(session, bucket, prefix, last_consumed.as_deref())?.is_some()
    };
    Ok((out, if truncated { last_consumed } else { None }))
}

async fn delimited_listing_async(
    session: &mut SessionState,
    bucket: &str,
    prefix: &str,
    delimiter: &str,
    start_after: Option<&str>,
    max_keys: usize,
) -> Result<(Vec<ListItem>, Option<String>), S3Reply> {
    require_read_quorum_async(session, bucket).await?;
    let (names, next) = delimited_listing_names(session, bucket, prefix, delimiter, start_after, max_keys)?;
    let mut items = Vec::with_capacity(names.len());
    for (name, is_prefix) in names {
        if is_prefix {
            items.push(ListItem {
                name,
                etag: String::new(),
                size: 0,
                last_modified: 0,
                is_prefix: true,
            });
        } else {
            let (etag, size, last_modified) = stored_object_stat_async(session, bucket, &name).await?;
            items.push(ListItem {
                name,
                etag,
                size,
                last_modified,
                is_prefix: false,
            });
        }
    }
    items.sort_by(|a, b| a.name.cmp(&b.name));
    Ok((items, next))
}

fn delimited_listing_sync(
    session: &mut SessionState,
    bucket: &str,
    prefix: &str,
    delimiter: &str,
    start_after: Option<&str>,
    max_keys: usize,
) -> Result<(Vec<ListItem>, Option<String>), S3Reply> {
    require_read_quorum(session, bucket)?;
    let (names, next) = delimited_listing_names(session, bucket, prefix, delimiter, start_after, max_keys)?;
    let mut items = Vec::with_capacity(names.len());
    for (name, is_prefix) in names {
        if is_prefix {
            items.push(ListItem {
                name,
                etag: String::new(),
                size: 0,
                last_modified: 0,
                is_prefix: true,
            });
        } else {
            let (etag, size, last_modified) = stored_object_stat(session, bucket, &name)?;
            items.push(ListItem {
                name,
                etag,
                size,
                last_modified,
                is_prefix: false,
            });
        }
    }
    items.sort_by(|a, b| a.name.cmp(&b.name));
    Ok((items, next))
}

/// Page `limit` visible keys after `cursor` from the ordered row map without
/// materializing the full matching set (`INV-006`). Internal control records
/// (`\0...`) are skipped and do not consume page slots.
fn collect_visible_keys_page(
    cat: &spacestorage_types::ContainerCatalog,
    id: spacestorage_types::ContainerId,
    after: Option<&str>,
    limit: usize,
    match_pat: Option<&str>,
) -> Result<(Vec<String>, Option<String>), spacestorage_types::TypeError> {
    let limit = limit.max(1);
    let mut collected = Vec::new();
    let mut cursor = after.map(str::to_string);
    let mut more = false;
    loop {
        let remaining = limit.saturating_sub(collected.len());
        if remaining == 0 {
            break;
        }
        let (raw, next) = cat.keys_page(id, cursor.as_deref(), remaining, match_pat)?;
        if raw.is_empty() {
            break;
        }
        let last_raw = raw.last().cloned();
        for key in raw {
            if !key.starts_with('\0') {
                collected.push(key);
            }
        }
        if next.is_some() {
            cursor = last_raw;
            if collected.len() >= limit {
                more = true;
                break;
            }
        } else {
            more = false;
            break;
        }
    }
    Ok((collected, if more { cursor } else { None }))
}

fn list_keys_page_from_catalog(
    session: &SessionState,
    bucket: &str,
    prefix: &str,
    start_after: Option<&str>,
    max_keys: usize,
) -> Result<(Vec<String>, Option<String>), S3Reply> {
    let cat = session.catalog.read().expect("catalog");
    let described = cat
        .describe(&session.namespace, bucket)
        .map_err(|e| S3Reply::Error {
            code: "NoSuchBucket".into(),
            message: e.to_string(),
        })?;
    let after = start_after.filter(|marker| {
        prefix.is_empty() || marker.starts_with(prefix)
    });
    let pat = if prefix.is_empty() {
        None
    } else {
        Some(format!("{prefix}*"))
    };
    collect_visible_keys_page(&cat, described.id, after, max_keys.max(1), pat.as_deref())
        .map_err(|e| S3Reply::Error {
            code: "InternalError".into(),
            message: e.to_string(),
        })
}

/// Sorted object keys for one prefix, returning at most `max_keys` entries after
/// `start_after` without materializing the full prefix (`INV-006`). The marker
/// is the last returned key when more keys exist.
pub async fn list_keys_page_async(
    session: &SessionState,
    bucket: &str,
    prefix: &str,
    start_after: Option<&str>,
    max_keys: usize,
) -> Result<(Vec<String>, Option<String>), S3Reply> {
    if !session.bucket_exists(bucket) {
        return Err(S3Reply::Error {
            code: "NoSuchBucket".into(),
            message: bucket.into(),
        });
    }
    require_read_quorum_async(session, bucket).await?;
    list_keys_page_from_catalog(session, bucket, prefix, start_after, max_keys)
}

pub fn list_keys_page(
    session: &SessionState,
    bucket: &str,
    prefix: &str,
    start_after: Option<&str>,
    max_keys: usize,
) -> Result<(Vec<String>, Option<String>), S3Reply> {
    list_keys_page_sync(session, bucket, prefix, start_after, max_keys)
}

fn list_keys_page_sync(
    session: &SessionState,
    bucket: &str,
    prefix: &str,
    start_after: Option<&str>,
    max_keys: usize,
) -> Result<(Vec<String>, Option<String>), S3Reply> {
    if !session.bucket_exists(bucket) {
        return Err(S3Reply::Error {
            code: "NoSuchBucket".into(),
            message: bucket.into(),
        });
    }
    require_read_quorum(session, bucket)?;
    list_keys_page_from_catalog(session, bucket, prefix, start_after, max_keys)
}

#[derive(Clone)]
struct ListItem {
    name: String,
    etag: String,
    size: u64,
    last_modified: u64,
    is_prefix: bool,
}

fn stored_etag(session: &mut SessionState, bucket: &str, key: &str) -> Result<String, S3Reply> {
    Ok(stored_object_stat(session, bucket, key)?.0)
}

/// `(etag, size, last_modified)` for one stored object; exposed through the
/// `object_layer` facade so non-S3 dialects (WebDAV PROPFIND) compute live
/// properties from the same stat S3 uses (022 R2/R10).
pub async fn stored_object_stat_async(
    session: &mut SessionState,
    bucket: &str,
    key: &str,
) -> Result<(String, u64, u64), S3Reply> {
    require_read_quorum_async(session, bucket).await?;
    match session
        .run_query_async(LogicalRequest::Point {
            container: bucket.into(),
            key: key.into(),
        })
        .await
    {
        Ok(r) if !r.rows.is_empty() => {
            let raw = r.rows[0]
                .get(1)
                .and_then(|x| x.as_ref())
                .map(|s| s.as_bytes().to_vec())
                .unwrap_or_default();
            let (meta, body) = meta::load_value(&raw);
            if let Some((_, total, _, _)) = crate::stream::parse_manifest(&body) {
                let etag = if meta.etag.is_empty() {
                    "\"\"".into()
                } else {
                    meta.etag
                };
                Ok((etag, total, meta.last_modified))
            } else {
                let etag = if meta.etag.is_empty() {
                    single_part_etag(&body)
                } else {
                    meta.etag
                };
                Ok((etag, body.len() as u64, meta.last_modified))
            }
        }
        Ok(_) => Ok((String::new(), 0, 0)),
        Err(e) => Err(e),
    }
}

/// Synchronous stat for unit tests and non-Tokio callers only.
pub fn stored_object_stat(
    session: &mut SessionState,
    bucket: &str,
    key: &str,
) -> Result<(String, u64, u64), S3Reply> {
    require_read_quorum(session, bucket)?;
    match session.exec(LogicalRequest::Point {
        container: bucket.into(),
        key: key.into(),
    }) {
        Ok(r) if !r.rows.is_empty() => {
            let raw = r.rows[0]
                .get(1)
                .and_then(|x| x.as_ref())
                .map(|s| s.as_bytes().to_vec())
                .unwrap_or_default();
            let (meta, body) = meta::load_value(&raw);
            if let Some((_, total, _, _)) = crate::stream::parse_manifest(&body) {
                let etag = if meta.etag.is_empty() {
                    "\"\"".into()
                } else {
                    meta.etag
                };
                Ok((etag, total, meta.last_modified))
            } else {
                let etag = if meta.etag.is_empty() {
                    single_part_etag(&body)
                } else {
                    meta.etag
                };
                Ok((etag, body.len() as u64, meta.last_modified))
            }
        }
        Ok(_) => Ok((String::new(), 0, 0)),
        Err(e) => Err(e),
    }
}

async fn build_listing_async(
    session: &mut SessionState,
    bucket: &str,
    keys: Vec<String>,
    prefix: &str,
    delimiter: &str,
) -> Result<Vec<ListItem>, S3Reply> {
    if delimiter.is_empty() {
        let mut items = Vec::with_capacity(keys.len());
        for k in keys {
            let (etag, size, last_modified) = stored_object_stat_async(session, bucket, &k).await?;
            items.push(ListItem {
                name: k,
                etag,
                size,
                last_modified,
                is_prefix: false,
            });
        }
        return Ok(items);
    }
    let mut prefixes = Vec::new();
    let mut plain = Vec::new();
    for key in keys {
        let rest = key.strip_prefix(prefix).unwrap_or(key.as_str());
        if let Some(idx) = rest.find(delimiter) {
            let cp = format!("{prefix}{}{delimiter}", &rest[..idx]);
            if !prefixes.contains(&cp) {
                prefixes.push(cp);
            }
        } else {
            plain.push(key);
        }
    }
    let mut items = Vec::new();
    for k in plain {
        let (etag, size, last_modified) = stored_object_stat_async(session, bucket, &k).await?;
        items.push(ListItem {
            name: k,
            etag,
            size,
            last_modified,
            is_prefix: false,
        });
    }
    for p in prefixes {
        items.push(ListItem {
            name: p,
            etag: String::new(),
            size: 0,
            last_modified: 0,
            is_prefix: true,
        });
    }
    items.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(items)
}

fn build_listing(
    session: &mut SessionState,
    bucket: &str,
    keys: Vec<String>,
    prefix: &str,
    delimiter: &str,
) -> Result<Vec<ListItem>, S3Reply> {
    if delimiter.is_empty() {
        let mut items = Vec::with_capacity(keys.len());
        for k in keys {
            let (etag, size, last_modified) = stored_object_stat(session, bucket, &k)?;
            items.push(ListItem {
                name: k,
                etag,
                size,
                last_modified,
                is_prefix: false,
            });
        }
        return Ok(items);
    }
    // Common prefixes are grouped on the first delimiter *after* `prefix`
    // (AWS ListObjects). Grouping from the start of the key hides objects
    // when the client lists `prefix=restic/keys/` with `delimiter=/`.
    let mut prefixes = Vec::new();
    let mut plain = Vec::new();
    for key in keys {
        let rest = key.strip_prefix(prefix).unwrap_or(key.as_str());
        if let Some(idx) = rest.find(delimiter) {
            let cp = format!("{prefix}{}{delimiter}", &rest[..idx]);
            if !prefixes.contains(&cp) {
                prefixes.push(cp);
            }
        } else {
            plain.push(key);
        }
    }
    let mut items = Vec::new();
    for k in plain {
        let (etag, size, last_modified) = stored_object_stat(session, bucket, &k)?;
        items.push(ListItem {
            name: k,
            etag,
            size,
            last_modified,
            is_prefix: false,
        });
    }
    for p in prefixes {
        items.push(ListItem {
            name: p,
            etag: String::new(),
            size: 0,
            last_modified: 0,
            is_prefix: true,
        });
    }
    items.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(items)
}

fn paginate_items(
    items: &[ListItem],
    max_keys: usize,
    start_after: Option<&str>,
) -> (Vec<ListItem>, bool) {
    let mut filtered: Vec<ListItem> = items
        .iter()
        .filter(|i| start_after.is_none_or(|m| i.name.as_str() > m))
        .cloned()
        .collect();
    filtered.sort_by(|a, b| a.name.cmp(&b.name));
    if filtered.len() <= max_keys {
        (filtered, false)
    } else {
        (filtered[..max_keys].to_vec(), true)
    }
}

const OPTS_KEY: &str = "\0opts";

/// Persist the container-options control record (S3 `\0opts`). Public through the
/// `object_layer` facade so WebDAV can set `collection-get` in the same record
/// (022 R6). Hidden from every listing.
pub fn store_bucket_opts(session: &mut SessionState, bucket: &str, opts: &[(String, String)]) {
    let body = opts
        .iter()
        .map(|(k, v)| format!("{k}\t{v}"))
        .collect::<Vec<_>>()
        .join("\n");
    let stored = meta::store_value(&ObjectMeta::default(), body.as_bytes());
    let _ = session.exec_async(LogicalRequest::Object {
        container: bucket.into(),
        key: OPTS_KEY.into(),
        bytes: stored,
    });
}

pub async fn store_bucket_opts_async(
    session: &mut SessionState,
    bucket: &str,
    opts: &[(String, String)],
) {
    let body = opts
        .iter()
        .map(|(k, v)| format!("{k}\t{v}"))
        .collect::<Vec<_>>()
        .join("\n");
    let stored = meta::store_value(&ObjectMeta::default(), body.as_bytes());
    let _ = session
        .run_query_async(LogicalRequest::Object {
            container: bucket.into(),
            key: OPTS_KEY.into(),
            bytes: stored,
        })
        .await;
}

/// Read the raw `name`/`value` container-options pairs from the S3 `\0opts`
/// control record (022 R6). Unlike [`bucket_opt_headers`], keys keep their raw
/// `name` (no `x-spacestorage-opt-` prefix). Absent record → empty vec.
pub fn read_bucket_opts(session: &mut SessionState, bucket: &str) -> Vec<(String, String)> {
    let raw = match session.exec(LogicalRequest::Point {
        container: bucket.into(),
        key: OPTS_KEY.into(),
    }) {
        Ok(r) if !r.rows.is_empty() => r.rows[0]
            .get(1)
            .and_then(|x| x.as_ref())
            .map(|s| s.as_bytes().to_vec())
            .unwrap_or_default(),
        _ => return Vec::new(),
    };
    let (_, body) = meta::load_value(&raw);
    let text = String::from_utf8_lossy(&body);
    text.lines()
        .filter_map(|line| {
            let (k, v) = line.split_once('\t')?;
            if k.is_empty() {
                return None;
            }
            Some((k.to_string(), v.to_string()))
        })
        .collect()
}

fn bucket_opt_headers(session: &mut SessionState, bucket: &str) -> Vec<(String, String)> {
    read_bucket_opts(session, bucket)
        .into_iter()
        .map(|(k, v)| (format!("x-spacestorage-opt-{k}"), v))
        .collect()
}

fn uuid_simple() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    format!("{}", SEQ.fetch_add(1, Ordering::Relaxed))
}

pub async fn copy_object_async(
    session: &mut SessionState,
    dest_bucket: &str,
    dest_key: &str,
    copy_source: &str,
    directive: &str,
    replace: &ObjectMeta,
) -> S3Reply {
    let trimmed = copy_source.trim().trim_start_matches('/');
    let Some((src_bucket, src_key)) = trimmed.split_once('/') else {
        return S3Reply::Error {
            code: "InvalidRequest".into(),
            message: "bad x-amz-copy-source".into(),
        };
    };
    if src_bucket != dest_bucket && !session.bucket_exists(src_bucket) {
        return S3Reply::Error {
            code: "NoSuchBucket".into(),
            message: src_bucket.into(),
        };
    }
    let (bytes, meta) = match get_object_async(session, "GETOBJECT", &[src_bucket, src_key]).await {
        S3Reply::Body(obj) => {
            let meta = if directive.eq_ignore_ascii_case("REPLACE") {
                let mut m = replace.clone();
                m.etag.clear();
                m
            } else {
                header_meta(&obj.headers)
            };
            (obj.bytes, meta)
        }
        S3Reply::ChunkedObject {
            bucket: src_bucket_name,
            staging,
            total,
            chunk_count,
            window,
            headers,
            ..
        } => {
            let meta = if directive.eq_ignore_ascii_case("REPLACE") {
                let mut m = replace.clone();
                m.etag.clear();
                m
            } else {
                header_meta(&headers)
            };
            let new_staging = uuid_simple();
            for index in 0..chunk_count {
                let chunk =
                    match read_staged_chunk_async(session, &src_bucket_name, &staging, index).await {
                        Ok(c) => c,
                        Err(e) => return e,
                    };
                if let Err(e) = stage_object_chunk_async(
                    session,
                    dest_bucket,
                    &new_staging,
                    index,
                    chunk,
                )
                .await
                {
                    abort_staged_chunks_async(session, dest_bucket, &new_staging, index).await;
                    return e;
                }
            }
            return match commit_staged_object_async(
                session,
                dest_bucket,
                dest_key,
                meta,
                &new_staging,
                total,
                window,
                chunk_count,
            )
            .await
            {
                S3Reply::OkHeaders(headers) => {
                    let etag = headers
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case("etag"))
                        .map(|(_, v)| v.clone())
                        .unwrap_or_default();
                    S3Reply::Xml(format!(
                        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><CopyObjectResult><ETag>{}</ETag></CopyObjectResult>",
                        crate::xml::xml_escape(&etag)
                    ))
                }
                other => other,
            };
        }
        S3Reply::Error { code, message } if code == "NoSuchKey" => {
            return S3Reply::Error { code, message };
        }
        other => return other,
    };
    let dest_etag = meta.etag.clone();
    match put_object_with_meta_async(session, dest_bucket, dest_key, bytes, meta).await {
        S3Reply::OkHeaders(headers) => {
            let etag = headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("etag"))
                .map(|(_, v)| v.clone())
                .unwrap_or(dest_etag);
            S3Reply::Xml(format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?><CopyObjectResult><ETag>{}</ETag></CopyObjectResult>",
                crate::xml::xml_escape(&etag)
            ))
        }
        S3Reply::Ok => {
            // Nested read on a request-path write must await (`030` T122).
            let etag = match load_stored_async(session, dest_bucket, dest_key).await {
                Some((meta, _)) if !meta.etag.is_empty() => meta.etag,
                Some(_) => "\"\"".into(),
                None => dest_etag,
            };
            S3Reply::Xml(format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?><CopyObjectResult><ETag>{}</ETag></CopyObjectResult>",
                crate::xml::xml_escape(&etag)
            ))
        }
        other => other,
    }
}

pub fn copy_object(
    session: &mut SessionState,
    dest_bucket: &str,
    dest_key: &str,
    copy_source: &str,
    directive: &str,
    replace: &ObjectMeta,
) -> S3Reply {
    let trimmed = copy_source.trim().trim_start_matches('/');
    let Some((src_bucket, src_key)) = trimmed.split_once('/') else {
        return S3Reply::Error {
            code: "InvalidRequest".into(),
            message: "bad x-amz-copy-source".into(),
        };
    };
    if src_bucket != dest_bucket && !session.bucket_exists(src_bucket) {
        return S3Reply::Error {
            code: "NoSuchBucket".into(),
            message: src_bucket.into(),
        };
    }
    let (bytes, meta) = match dispatch(session, "GETOBJECT", &[src_bucket, src_key]) {
        S3Reply::Body(obj) => {
            let meta = if directive.eq_ignore_ascii_case("REPLACE") {
                let mut m = replace.clone();
                m.etag.clear();
                m
            } else {
                header_meta(&obj.headers)
            };
            (obj.bytes, meta)
        }
        S3Reply::ChunkedObject {
            bucket: src_bucket_name,
            staging,
            total,
            chunk_count,
            window,
            headers,
            ..
        } => {
            let meta = if directive.eq_ignore_ascii_case("REPLACE") {
                let mut m = replace.clone();
                m.etag.clear();
                m
            } else {
                header_meta(&headers)
            };
            let new_staging = uuid_simple();
            for index in 0..chunk_count {
                let chunk = match read_staged_chunk(session, &src_bucket_name, &staging, index) {
                    Ok(c) => c,
                    Err(e) => return e,
                };
                if let Err(e) = stage_object_chunk(session, dest_bucket, &new_staging, index, chunk)
                {
                    abort_staged_chunks(session, dest_bucket, &new_staging, index);
                    return e;
                }
            }
            return match commit_staged_object(
                session,
                dest_bucket,
                dest_key,
                meta,
                &new_staging,
                total,
                window,
                chunk_count,
            ) {
                S3Reply::OkHeaders(headers) => {
                    let etag = headers
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case("etag"))
                        .map(|(_, v)| v.clone())
                        .unwrap_or_default();
                    S3Reply::Xml(format!(
                        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><CopyObjectResult><ETag>{}</ETag></CopyObjectResult>",
                        crate::xml::xml_escape(&etag)
                    ))
                }
                other => other,
            };
        }
        S3Reply::Error { code, message } if code == "NoSuchKey" => {
            return S3Reply::Error { code, message };
        }
        other => return other,
    };
    let dest_etag = meta.etag.clone();
    match put_object_with_meta(session, dest_bucket, dest_key, bytes, meta) {
        S3Reply::OkHeaders(headers) => {
            let etag = headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("etag"))
                .map(|(_, v)| v.clone())
                .unwrap_or(dest_etag);
            S3Reply::Xml(format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?><CopyObjectResult><ETag>{}</ETag></CopyObjectResult>",
                crate::xml::xml_escape(&etag)
            ))
        }
        S3Reply::Ok => {
            let etag = match stored_etag(session, dest_bucket, dest_key) {
                Ok(etag) => etag,
                Err(e) => return e,
            };
            S3Reply::Xml(format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?><CopyObjectResult><ETag>{}</ETag></CopyObjectResult>",
                crate::xml::xml_escape(&etag)
            ))
        }
        other => other,
    }
}

fn header_meta(headers: &[(String, String)]) -> ObjectMeta {
    let mut meta = ObjectMeta::default();
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("content-type") {
            meta.content_type = v.clone();
        } else if k.eq_ignore_ascii_case("cache-control") {
            meta.cache_control = v.clone();
        } else if k.eq_ignore_ascii_case("content-disposition") {
            meta.content_disposition = v.clone();
        } else if k.eq_ignore_ascii_case("content-encoding") {
            meta.content_encoding = v.clone();
        } else if k.eq_ignore_ascii_case("etag") {
            meta.etag = v.clone();
        } else if k.eq_ignore_ascii_case("last-modified") {
            if let Some(ts) = crate::meta::parse_http_date(v) {
                meta.last_modified = ts;
            }
        } else if let Some(name) = k
            .strip_prefix("x-amz-meta-")
            .or_else(|| k.strip_prefix("X-Amz-Meta-"))
        {
            meta.user_meta.push((name.to_string(), v.clone()));
        }
    }
    meta
}

fn map_type_op(name: &str) -> String {
    match name.trim() {
        "kv" | "kv_store" | "kv_collection" | "K/V Store" => "ensure_kv_store".into(),
        "document_store" | "document" | "Document Store" => "ensure_document_store".into(),
        "relational_table" | "Relational Table" => "ensure_relational_table".into(),
        "object_collection" | "Object Collection" | "" => "ensure_object_collection".into(),
        other => format!("ensure_{other}"),
    }
}

fn grant_for(op: &str) -> Verb {
    match op {
        "LISTBUCKETS"
        | "HEADBUCKET"
        | "GETBUCKETLOCATION"
        | "LISTOBJECTSV2"
        | "LISTOBJECTS"
        | "GETOBJECT"
        | "HEADOBJECT"
        | "LISTPARTS"
        | "LISTMULTIPARTUPLOADS" => Verb::READ,
        "CREATEBUCKET" => Verb::CREATE,
        "DELETEBUCKET" => Verb::DROP,
        _ => Verb::WRITE,
    }
}

/// `030` T042/T122: async dispatch for the handler. Request-path writes await
/// the commit path; remaining verbs reuse the classified synchronous dispatcher.
pub async fn dispatch_async(session: &mut SessionState, verb: &str, args: &[&str]) -> S3Reply {
    let upper = verb.to_ascii_uppercase().replace('-', "_");
    match classify_outcome(session.profile, ProtocolId::S3, &upper) {
        ClassifyOutcome::Must => {}
        ClassifyOutcome::MustNot(err) => {
            if matches!(upper.as_str(), "UPLOADPARTCOPY" | "GETOBJECTATTRIBUTES") {
                return S3Reply::Error {
                    code: "NotImplemented".into(),
                    message: format!("{upper} is not yet implemented"),
                };
            }
            return refuse(&upper, err);
        }
    }
    if !session.namespace_bound && upper != "LISTBUCKETS" {
        return S3Reply::Error {
            code: "AccessDenied".into(),
            message: "UnboundCredential".into(),
        };
    }
    if let Err(e) = session.require_grant(grant_for(&upper)) {
        return e;
    }
    match upper.as_str() {
        "CREATEBUCKET" => {
            let bucket = args.first().copied().unwrap_or("bucket");
            session.create_bucket_async(bucket).await
        }
        "PUTOBJECT" => {
            let bucket = args.first().copied().unwrap_or("bucket");
            let key = args.get(1).copied().unwrap_or("key");
            let body = args.get(2).copied().unwrap_or("").as_bytes().to_vec();
            if let Err(e) = session.ensure_bucket_if_missing(bucket, None).await {
                return e;
            }
            put_object_with_meta_async(session, bucket, key, body, ObjectMeta::default()).await
        }
        "CREATEMULTIPARTUPLOAD" => create_multipart_upload_async(session, args).await,
        "COMPLETEMULTIPARTUPLOAD" => complete_multipart_upload_async(session, args).await,
        "UPLOADPART" => {
            let upload_id = args.first().copied().unwrap_or("");
            let part_number = args.get(1).and_then(|s| s.parse::<u32>().ok()).unwrap_or(1);
            let body = args.get(2).copied().unwrap_or("").as_bytes().to_vec();
            upload_part_bytes_async(session, upload_id, part_number, body).await
        }
        "DELETEOBJECT" => delete_object_async(session, args).await,
        "DELETEOBJECTS" => delete_objects_async(session, args).await,
        "GETOBJECT" | "HEADOBJECT" => get_object_async(session, &upper, args).await,
        "LISTOBJECTSV2" | "LISTOBJECTS" => list_objects_async(session, &upper, args).await,
        "HEADBUCKET" => {
            let bucket = args.first().copied().unwrap_or("bucket");
            if session.bucket_exists(bucket) {
                S3Reply::Head {
                    content_length: 0,
                    headers: bucket_opt_headers(session, bucket),
                }
            } else {
                S3Reply::Error {
                    code: "NoSuchBucket".into(),
                    message: bucket.into(),
                }
            }
        }
        "GETBUCKETLOCATION" => {
            let bucket = args.first().copied().unwrap_or("bucket");
            if !session.bucket_exists(bucket) {
                return S3Reply::Error {
                    code: "NoSuchBucket".into(),
                    message: bucket.into(),
                };
            }
            S3Reply::Xml(bucket_location_xml(&session.region))
        }
        "LISTPARTS" => list_parts_async(session, args).await,
        "LISTMULTIPARTUPLOADS" => list_multipart_uploads_async(session, args).await,
        "COPYOBJECT" => {
            let dest_bucket = args.first().copied().unwrap_or("bucket");
            let dest_key = args.get(1).copied().unwrap_or("key");
            let copy_source = args.get(2).copied().unwrap_or("");
            copy_object_async(
                session,
                dest_bucket,
                dest_key,
                copy_source,
                "COPY",
                &ObjectMeta::default(),
            )
            .await
        }
        "ABORTMULTIPARTUPLOAD" => abort_multipart_upload_async(session, args).await,
        "DELETEBUCKET" => delete_bucket_async(session, args).await,
        _ => dispatch(session, verb, args),
    }
}

async fn create_multipart_upload_async(session: &mut SessionState, args: &[&str]) -> S3Reply {
    let bucket = args.first().copied().unwrap_or("bucket");
    let key = args.get(1).copied().unwrap_or("key");
    if let Err(e) = session.ensure_bucket_if_missing(bucket, None).await {
        return e;
    }
    if let Err(e) = session
        .ensure_bucket_if_missing(UPLOAD_CONTAINER, Some("ensure_object_collection"))
        .await
    {
        return e;
    }
    let upload_id = format!("mpu-{}", uuid_simple());
    {
        session.multipart.write().expect("multipart").create(
            upload_id.clone(),
            bucket.into(),
            key.into(),
            session.namespace.clone(),
        );
    }
    match persist_upload_async(session, &upload_id).await {
        Ok(()) => S3Reply::Xml(initiate_multipart_xml(&upload_id)),
        Err(e) => {
            session
                .multipart
                .write()
                .expect("multipart")
                .remove_for(&upload_id, &session.namespace);
            e
        }
    }
}

async fn delete_object_async(session: &mut SessionState, args: &[&str]) -> S3Reply {
    let bucket = args.first().copied().unwrap_or("bucket");
    let key = args.get(1).copied().unwrap_or("key");
    if !session.bucket_exists(bucket) {
        return S3Reply::Error {
            code: "NoSuchBucket".into(),
            message: bucket.into(),
        };
    }
    let staged = load_stored_async(session, bucket, key).await.and_then(|(_, body)| {
        crate::stream::parse_manifest(&body).map(|(staging, _, _, chunks)| (staging, chunks))
    });
    if let Err(e) = session
        .run_query_async(LogicalRequest::Mutate {
            container: bucket.into(),
            op: "delete".into(),
            sql: key.into(),
        })
        .await
    {
        return e;
    }
    if let Some((staging, chunks)) = staged {
        abort_staged_chunks_async(session, bucket, &staging, chunks).await;
    }
    S3Reply::NoContent
}

async fn delete_objects_async(session: &mut SessionState, args: &[&str]) -> S3Reply {
    let bucket = args.first().copied().unwrap_or("bucket");
    let body = args.get(1).copied().unwrap_or("");
    let (keys, quiet) = parse_delete_keys(body);
    let mut deleted = Vec::new();
    let mut errors = Vec::new();
    for key in &keys {
        match delete_object_async(session, &[bucket, key]).await {
            S3Reply::NoContent => deleted.push(key.as_str()),
            S3Reply::Error { code, message } => {
                errors.push((key.clone(), code, message));
            }
            other => {
                errors.push((
                    key.clone(),
                    "InternalError".into(),
                    format!("unexpected delete reply: {other:?}"),
                ));
            }
        }
    }
    S3Reply::Xml(delete_objects_result_xml(&deleted, &errors, quiet))
}

async fn abort_multipart_upload_async(session: &mut SessionState, args: &[&str]) -> S3Reply {
    let upload_id = args.first().copied().unwrap_or("");
    match load_upload_async(session, upload_id).await {
        Ok(true) => {}
        Ok(false) => {
            return S3Reply::Error {
                code: "NoSuchUpload".into(),
                message: upload_id.into(),
            };
        }
        Err(e) => return e,
    }
    let upload = session
        .multipart
        .write()
        .expect("multipart")
        .get_for(upload_id, &session.namespace)
        .cloned();
    let Some(upload) = upload else {
        return S3Reply::Error {
            code: "NoSuchUpload".into(),
            message: upload_id.into(),
        };
    };
    let parts: Vec<(u32, u64)> = upload.parts.iter().map(|p| (p.number, p.size)).collect();
    match delete_persisted_upload_async(session, upload_id, &parts).await {
        Ok(()) => {
            session
                .multipart
                .write()
                .expect("multipart")
                .remove_for(upload_id, &session.namespace);
            S3Reply::NoContent
        }
        Err(e) => e,
    }
}

async fn delete_bucket_async(session: &mut SessionState, args: &[&str]) -> S3Reply {
    let bucket = args.first().copied().unwrap_or("bucket");
    match session.bucket_empty_async(bucket).await {
        Ok(true) => match session
            .run_query_async(LogicalRequest::TypeOp {
                container: bucket.into(),
                op: "drop".into(),
            })
            .await
        {
            Ok(_) => S3Reply::NoContent,
            Err(e) => e,
        },
        Ok(false) => S3Reply::Error {
            code: "BucketNotEmpty".into(),
            message: bucket.into(),
        },
        Err(e) => e,
    }
}

async fn complete_multipart_upload_async(session: &mut SessionState, args: &[&str]) -> S3Reply {
    let upload_id = args.first().copied().unwrap_or("");
    let complete_xml = args.get(1).copied().unwrap_or("");
    match load_upload_async(session, upload_id).await {
        Ok(true) => {}
        Ok(false) => {
            return S3Reply::Error {
                code: "NoSuchUpload".into(),
                message: upload_id.into(),
            };
        }
        Err(e) => return e,
    }
    let upload = {
        let mut mp = session.multipart.write().expect("multipart");
        mp.expire_idle();
        mp.get_for(upload_id, &session.namespace).cloned()
    };
    let Some(upload) = upload else {
        return S3Reply::Error {
            code: "NoSuchUpload".into(),
            message: upload_id.into(),
        };
    };
    let by_number: std::collections::HashMap<u32, crate::multipart::PartRecord> =
        upload.parts.into_iter().map(|p| (p.number, p)).collect();

    let selected: Vec<crate::multipart::PartRecord> = if complete_xml.is_empty() {
        let mut parts: Vec<_> = by_number.into_values().collect();
        parts.sort_by_key(|p| p.number);
        parts
    } else if let Some(listed) = parse_complete_multipart_parts(complete_xml) {
        let mut prev = 0u32;
        let mut picked = Vec::with_capacity(listed.len());
        for (number, etag) in listed {
            if number <= prev {
                return S3Reply::Error {
                    code: "InvalidPartOrder".into(),
                    message: "parts out of order".into(),
                };
            }
            prev = number;
            let Some(part) = by_number.get(&number) else {
                return S3Reply::Error {
                    code: "InvalidPart".into(),
                    message: format!("missing part {number}"),
                };
            };
            if !etag_matches(&part.etag, &etag) {
                return S3Reply::Error {
                    code: "InvalidPart".into(),
                    message: format!("etag mismatch for part {number}"),
                };
            }
            picked.push(part.clone());
        }
        picked
    } else {
        return S3Reply::Error {
            code: "MalformedXML".into(),
            message: "invalid CompleteMultipartUpload".into(),
        };
    };

    let min = session.multipart_min_part;
    if selected.len() > 1 {
        for part in &selected[..selected.len() - 1] {
            if part.size < min {
                return S3Reply::Error {
                    code: "EntityTooSmall".into(),
                    message: format!("part {} below minimum {}", part.number, min),
                };
            }
        }
    }

    let total: u64 = selected.iter().map(|p| p.size).sum();
    if let Err(e) = session.limit_services.limits().check_value(total) {
        return S3Reply::Error {
            code: "limit_exceeded".into(),
            message: e.to_string(),
        };
    }
    let Some(upload) = session
        .multipart
        .write()
        .expect("multipart")
        .remove_for(upload_id, &session.namespace)
    else {
        return S3Reply::Error {
            code: "NoSuchUpload".into(),
            message: upload_id.into(),
        };
    };

    let mut etags = Vec::new();
    let part_ids: Vec<(u32, u64)> = selected.iter().map(|p| (p.number, p.size)).collect();
    for p in &selected {
        etags.push(p.etag.clone());
    }
    let mut meta = ObjectMeta::default();
    let etag = multipart_etag(&etags);
    meta.etag = etag.clone();
    let bucket = upload.bucket.clone();
    let key = upload.key.clone();
    let committed =
        publish_completed_object_async(session, &bucket, &key, meta, upload_id, &selected, total)
            .await;
    match committed {
        S3Reply::OkHeaders(_) | S3Reply::Ok => {
            match delete_persisted_upload_async(session, upload_id, &part_ids).await {
                Ok(()) => S3Reply::Xml(complete_multipart_upload_result(&bucket, &key, &etag)),
                Err(e) => e,
            }
        }
        other => other,
    }
}

async fn publish_completed_object_async(
    session: &mut SessionState,
    bucket: &str,
    key: &str,
    meta: ObjectMeta,
    upload_id: &str,
    parts: &[crate::multipart::PartRecord],
    total: u64,
) -> S3Reply {
    if total > crate::stream::CHUNK_WINDOW as u64 {
        let staging = uuid_simple();
        let mut index = 0u32;
        for part in parts {
            for ci in 0..piece_count(part.size) {
                let bytes = match read_part_piece_async(session, upload_id, part.number, ci).await {
                    Ok(bytes) => bytes,
                    Err(e) => {
                        abort_staged_chunks_async(session, bucket, &staging, index).await;
                        return e;
                    }
                };
                if let Err(e) =
                    stage_object_chunk_async(session, bucket, &staging, index, bytes).await
                {
                    abort_staged_chunks_async(session, bucket, &staging, index).await;
                    return e;
                }
                index += 1;
            }
        }
        return commit_staged_object_async(
            session,
            bucket,
            key,
            meta,
            &staging,
            total,
            crate::stream::CHUNK_WINDOW,
            index,
        )
        .await;
    }
    let mut assembled = Vec::new();
    for part in parts {
        for ci in 0..piece_count(part.size) {
            match read_part_piece_async(session, upload_id, part.number, ci).await {
                Ok(bytes) => assembled.extend_from_slice(&bytes),
                Err(e) => return e,
            }
        }
    }
    put_object_with_meta_async(session, bucket, key, assembled, meta).await
}

async fn list_objects_async(session: &mut SessionState, upper: &str, args: &[&str]) -> S3Reply {
    let bucket = args.first().copied().unwrap_or("bucket");
    let prefix = args.get(1).copied().unwrap_or("");
    let (start_after, max_keys) = if upper == "LISTOBJECTS" {
        let marker = args.get(2).filter(|s| !s.is_empty()).map(|s| *s);
        let max_keys = args
            .get(3)
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(1000);
        (marker, max_keys)
    } else {
        let max_keys = args
            .get(2)
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(1000);
        let token = args.get(3).filter(|s| !s.is_empty()).map(|s| *s);
        let start_after = args.get(6).filter(|s| !s.is_empty()).map(|s| *s);
        (token.or(start_after), max_keys)
    };
    if !session.bucket_exists(bucket) {
        return S3Reply::Error {
            code: "NoSuchBucket".into(),
            message: bucket.into(),
        };
    }
    if let Err(e) = require_read_quorum_async(session, bucket).await {
        return e;
    }
    let delimiter = args.get(4).copied().unwrap_or("");
    let encoding = args.get(5).map(|s| *s == "url").unwrap_or(false);
    let legacy_v1 = upper == "LISTOBJECTS";
    let (page, next_key) = if delimiter.is_empty() {
        let (keys, next_key) =
            match list_keys_page_async(session, bucket, prefix, start_after, max_keys).await {
                Ok(page) => page,
                Err(e) => return e,
            };
        let items = match build_listing_async(session, bucket, keys, prefix, delimiter).await {
            Ok(items) => items,
            Err(e) => return e,
        };
        (items, next_key)
    } else {
        match delimited_listing_async(session, bucket, prefix, delimiter, start_after, max_keys).await
        {
            Ok(page) => page,
            Err(e) => return e,
        }
    };
    let truncated = next_key.is_some();
    let cont = if truncated {
        next_key.as_deref()
    } else {
        None
    };
    let page_keys: Vec<(String, String, u64, u64)> = page
        .iter()
        .filter(|i| !i.is_prefix)
        .map(|i| (i.name.clone(), i.etag.clone(), i.size, i.last_modified))
        .collect();
    let prefixes: Vec<String> = page
        .iter()
        .filter(|i| i.is_prefix)
        .map(|i| i.name.clone())
        .collect();
    S3Reply::Xml(list_objects_v2_xml(
        bucket, &page_keys, &prefixes, truncated, cont, encoding, legacy_v1,
    ))
}

async fn list_parts_async(session: &mut SessionState, args: &[&str]) -> S3Reply {
    let upload_id = args.get(2).copied().unwrap_or("");
    match load_upload_async(session, upload_id).await {
        Ok(true) => {}
        Ok(false) => {
            return S3Reply::Error {
                code: "NoSuchUpload".into(),
                message: upload_id.into(),
            };
        }
        Err(e) => return e,
    }
    let mut mp = session.multipart.write().expect("multipart");
    let Some(upload) = mp.get_for(upload_id, &session.namespace) else {
        return S3Reply::Error {
            code: "NoSuchUpload".into(),
            message: upload_id.into(),
        };
    };
    let parts: Vec<(u32, String)> = upload
        .parts
        .iter()
        .map(|p| (p.number, p.etag.clone()))
        .collect();
    S3Reply::Xml(list_parts_xml(upload_id, &parts))
}

const DEFAULT_MAX_MULTIPART_UPLOADS: usize = 1000;

fn parse_max_multipart_uploads(raw: &str) -> usize {
    if raw.is_empty() {
        return DEFAULT_MAX_MULTIPART_UPLOADS;
    }
    raw.parse::<usize>()
        .unwrap_or(DEFAULT_MAX_MULTIPART_UPLOADS)
        .clamp(1, DEFAULT_MAX_MULTIPART_UPLOADS)
}

async fn list_multipart_uploads_async(session: &mut SessionState, args: &[&str]) -> S3Reply {
    let bucket = args.first().copied().unwrap_or("bucket");
    let prefix = args.get(1).copied().unwrap_or("");
    let max_uploads = parse_max_multipart_uploads(args.get(2).copied().unwrap_or(""));
    let key_marker = args.get(3).copied().unwrap_or("");
    let upload_id_marker = args.get(4).copied().unwrap_or("");
    if let Err(e) = require_read_quorum_async(session, bucket).await {
        return e;
    }
    let (page, is_truncated, next_key, next_id) =
        match collect_multipart_upload_page_async(
            session,
            bucket,
            prefix,
            max_uploads,
            key_marker,
            upload_id_marker,
        )
        .await
        {
            Ok(page) => page,
            Err(e) => return e,
        };
    S3Reply::Xml(list_multipart_uploads_xml(
        bucket,
        &page,
        max_uploads,
        key_marker,
        upload_id_marker,
        is_truncated,
        next_key.as_deref(),
        next_id.as_deref(),
    ))
}

async fn get_object_async(session: &mut SessionState, upper: &str, args: &[&str]) -> S3Reply {
    let bucket = args.first().copied().unwrap_or("bucket");
    let key = args.get(1).copied().unwrap_or("key");
    if !session.bucket_exists(bucket) {
        return S3Reply::Error {
            code: "NoSuchBucket".into(),
            message: bucket.into(),
        };
    }
    if let Err(e) = require_read_quorum_async(session, bucket).await {
        return e;
    }
    match session
        .run_query_async(LogicalRequest::Point {
            container: bucket.into(),
            key: key.into(),
        })
        .await
    {
        Ok(r) => get_object_reply(upper, bucket, key, r),
        Err(e) => e,
    }
}

fn get_object_reply(upper: &str, bucket: &str, key: &str, r: QueryResult) -> S3Reply {
    if r.rows.is_empty() {
        return S3Reply::Error {
            code: "NoSuchKey".into(),
            message: key.into(),
        };
    }
    let raw = r.rows[0]
        .get(1)
        .and_then(|x| x.as_ref())
        .map(|s| s.as_bytes().to_vec())
        .unwrap_or_default();
    let (mut meta, body) = meta::load_value(&raw);
    if let Some((staging, total, window, chunks)) = crate::stream::parse_manifest(&body) {
        if meta.etag.is_empty() {
            meta.etag = "\"\"".into();
        }
        let headers = meta::response_headers(&meta, total);
        if upper == "HEADOBJECT" {
            S3Reply::Head {
                content_length: total,
                headers,
            }
        } else {
            S3Reply::ChunkedObject {
                bucket: bucket.to_string(),
                key: key.to_string(),
                staging,
                total,
                chunk_count: chunks,
                window,
                headers,
                status: 200,
                range: None,
            }
        }
    } else {
        if meta.etag.is_empty() {
            meta.etag = single_part_etag(&body);
        }
        let headers = meta::response_headers(&meta, body.len() as u64);
        if upper == "HEADOBJECT" {
            S3Reply::Head {
                content_length: body.len() as u64,
                headers,
            }
        } else {
            S3Reply::Body(ObjectReply {
                bytes: body,
                status: 200,
                headers,
            })
        }
    }
}

pub fn dispatch(session: &mut SessionState, verb: &str, args: &[&str]) -> S3Reply {
    let upper = verb.to_ascii_uppercase().replace('-', "_");
    match classify_outcome(session.profile, ProtocolId::S3, &upper) {
        ClassifyOutcome::Must => {}
        ClassifyOutcome::MustNot(err) => {
            if matches!(upper.as_str(), "UPLOADPARTCOPY" | "GETOBJECTATTRIBUTES") {
                return S3Reply::Error {
                    code: "NotImplemented".into(),
                    message: format!("{upper} is not yet implemented"),
                };
            }
            return refuse(&upper, err);
        }
    }

    if !session.namespace_bound && upper != "LISTBUCKETS" {
        return S3Reply::Error {
            code: "AccessDenied".into(),
            message: "UnboundCredential".into(),
        };
    }

    if let Err(e) = session.require_grant(grant_for(&upper)) {
        return e;
    }
    match upper.as_str() {
        "LISTBUCKETS" => {
            if !session.namespace_bound {
                return S3Reply::Error {
                    code: "AccessDenied".into(),
                    message: "UnboundCredential".into(),
                };
            }
            let cat = session.catalog.read().expect("catalog");
            let buckets: Vec<(String, String)> = cat
                .list()
                .filter(|c| c.namespace.as_str() == session.namespace)
                .filter(|c| !is_hidden_system_container(c.name.as_str()))
                .map(|c| {
                    let raw = c.name.as_str();
                    (s3_bucket_list_name(raw), c.model.machine_name().to_string())
                })
                .collect();
            S3Reply::Xml(list_buckets_xml(&buckets))
        }
        "HEADBUCKET" => {
            let bucket = args.first().copied().unwrap_or("bucket");
            if session.bucket_exists(bucket) {
                S3Reply::Head {
                    content_length: 0,
                    headers: bucket_opt_headers(session, bucket),
                }
            } else {
                S3Reply::Error {
                    code: "NoSuchBucket".into(),
                    message: bucket.into(),
                }
            }
        }
        "CREATEBUCKET" => {
            let bucket = args.first().copied().unwrap_or("bucket");
            session.create_bucket_sync(bucket)
        }
        "DELETEBUCKET" => {
            let bucket = args.first().copied().unwrap_or("bucket");
            match session.bucket_empty(bucket) {
                Ok(true) => match session.exec(LogicalRequest::TypeOp {
                    container: bucket.into(),
                    op: "drop".into(),
                }) {
                    Ok(_) => S3Reply::NoContent,
                    Err(e) => e,
                },
                Ok(false) => S3Reply::Error {
                    code: "BucketNotEmpty".into(),
                    message: bucket.into(),
                },
                Err(e) => e,
            }
        }
        "GETBUCKETLOCATION" => {
            let bucket = args.first().copied().unwrap_or("bucket");
            if !session.bucket_exists(bucket) {
                return S3Reply::Error {
                    code: "NoSuchBucket".into(),
                    message: bucket.into(),
                };
            }
            S3Reply::Xml(bucket_location_xml(&session.region))
        }
        "PUTOBJECT" => {
            let bucket = args.first().copied().unwrap_or("bucket");
            let key = args.get(1).copied().unwrap_or("key");
            let body = args.get(2).copied().unwrap_or("").as_bytes().to_vec();
            put_object_bytes(session, bucket, key, body)
        }
        "GETOBJECT" | "HEADOBJECT" => {
            let bucket = args.first().copied().unwrap_or("bucket");
            let key = args.get(1).copied().unwrap_or("key");
            if !session.bucket_exists(bucket) {
                return S3Reply::Error {
                    code: "NoSuchBucket".into(),
                    message: bucket.into(),
                };
            }
            if let Err(e) = require_read_quorum(session, bucket) {
                return e;
            }
            match session.exec(LogicalRequest::Point {
                container: bucket.into(),
                key: key.into(),
            }) {
                Ok(r) => get_object_reply(&upper, bucket, key, r),
                Err(e) => e,
            }
        }
        "DELETEOBJECT" => {
            let bucket = args.first().copied().unwrap_or("bucket");
            let key = args.get(1).copied().unwrap_or("key");
            if !session.bucket_exists(bucket) {
                return S3Reply::Error {
                    code: "NoSuchBucket".into(),
                    message: bucket.into(),
                };
            }
            let staged = load_stored(session, bucket, key).and_then(|(_, body)| {
                crate::stream::parse_manifest(&body)
                    .map(|(staging, _, _, chunks)| (staging, chunks))
            });
            if let Err(e) = session.exec_async(LogicalRequest::Mutate {
                container: bucket.into(),
                op: "delete".into(),
                sql: key.into(),
            }) {
                return e;
            }
            if let Some((staging, chunks)) = staged {
                abort_staged_chunks(session, bucket, &staging, chunks);
            }
            S3Reply::NoContent
        }
        "LISTOBJECTSV2" | "LISTOBJECTS" => {
            let bucket = args.first().copied().unwrap_or("bucket");
            let prefix = args.get(1).copied().unwrap_or("");
            let (start_after, max_keys) = if upper == "LISTOBJECTS" {
                let marker = args.get(2).filter(|s| !s.is_empty()).map(|s| *s);
                let max_keys = args
                    .get(3)
                    .and_then(|s| s.parse::<usize>().ok())
                    .filter(|n| *n > 0)
                    .unwrap_or(1000);
                (marker, max_keys)
            } else {
                let max_keys = args
                    .get(2)
                    .and_then(|s| s.parse::<usize>().ok())
                    .filter(|n| *n > 0)
                    .unwrap_or(1000);
                let token = args.get(3).filter(|s| !s.is_empty()).map(|s| *s);
                let start_after = args.get(6).filter(|s| !s.is_empty()).map(|s| *s);
                (token.or(start_after), max_keys)
            };
            if !session.bucket_exists(bucket) {
                return S3Reply::Error {
                    code: "NoSuchBucket".into(),
                    message: bucket.into(),
                };
            }
            let delimiter = args.get(4).copied().unwrap_or("");
            let encoding = args.get(5).map(|s| *s == "url").unwrap_or(false);
            let legacy_v1 = upper == "LISTOBJECTS";
            let (page, next_key) = if delimiter.is_empty() {
                let (keys, next_key) =
                    match list_keys_page_sync(session, bucket, prefix, start_after, max_keys) {
                        Ok(page) => page,
                        Err(e) => return e,
                    };
                let items = match build_listing(session, bucket, keys, prefix, delimiter) {
                    Ok(items) => items,
                    Err(e) => return e,
                };
                (items, next_key)
            } else {
                match delimited_listing_sync(
                    session, bucket, prefix, delimiter, start_after, max_keys,
                ) {
                    Ok(page) => page,
                    Err(e) => return e,
                }
            };
            let truncated = next_key.is_some();
            let cont = if truncated {
                next_key.as_deref()
            } else {
                None
            };
            let page_keys: Vec<(String, String, u64, u64)> = page
                .iter()
                .filter(|i| !i.is_prefix)
                .map(|i| (i.name.clone(), i.etag.clone(), i.size, i.last_modified))
                .collect();
            let prefixes: Vec<String> = page
                .iter()
                .filter(|i| i.is_prefix)
                .map(|i| i.name.clone())
                .collect();
            S3Reply::Xml(list_objects_v2_xml(
                bucket, &page_keys, &prefixes, truncated, cont, encoding, legacy_v1,
            ))
        }
        "CREATEMULTIPARTUPLOAD" => {
            let bucket = args.first().copied().unwrap_or("bucket");
            let key = args.get(1).copied().unwrap_or("key");
            let _ = session.ensure_bucket_sync(bucket, None);
            let upload_id = format!("mpu-{}", uuid_simple());
            {
                session.multipart.write().expect("multipart").create(
                    upload_id.clone(),
                    bucket.into(),
                    key.into(),
                    session.namespace.clone(),
                );
            }
            match persist_upload(session, &upload_id) {
                Ok(()) => S3Reply::Xml(initiate_multipart_xml(&upload_id)),
                Err(e) => {
                    session
                        .multipart
                        .write()
                        .expect("multipart")
                        .remove_for(&upload_id, &session.namespace);
                    e
                }
            }
        }
        "UPLOADPART" => {
            let upload_id = args.first().copied().unwrap_or("");
            let part_number = args.get(1).and_then(|s| s.parse::<u32>().ok()).unwrap_or(1);
            let body = args.get(2).copied().unwrap_or("").as_bytes().to_vec();
            upload_part_bytes(session, upload_id, part_number, body)
        }
        "COMPLETEMULTIPARTUPLOAD" => {
            let upload_id = args.first().copied().unwrap_or("");
            let complete_xml = args.get(1).copied().unwrap_or("");
            match load_upload(session, upload_id) {
                Ok(true) => {}
                Ok(false) => {
                    return S3Reply::Error {
                        code: "NoSuchUpload".into(),
                        message: upload_id.into(),
                    };
                }
                Err(e) => return e,
            }
            let upload = {
                let mut mp = session.multipart.write().expect("multipart");
                mp.expire_idle();
                mp.get_for(upload_id, &session.namespace).cloned()
            };
            let Some(upload) = upload else {
                return S3Reply::Error {
                    code: "NoSuchUpload".into(),
                    message: upload_id.into(),
                };
            };
            let by_number: std::collections::HashMap<u32, crate::multipart::PartRecord> =
                upload.parts.into_iter().map(|p| (p.number, p)).collect();

            let selected: Vec<crate::multipart::PartRecord> = if complete_xml.is_empty() {
                let mut parts: Vec<_> = by_number.into_values().collect();
                parts.sort_by_key(|p| p.number);
                parts
            } else if let Some(listed) = parse_complete_multipart_parts(complete_xml) {
                let mut prev = 0u32;
                let mut picked = Vec::with_capacity(listed.len());
                for (number, etag) in listed {
                    if number <= prev {
                        return S3Reply::Error {
                            code: "InvalidPartOrder".into(),
                            message: "parts out of order".into(),
                        };
                    }
                    prev = number;
                    let Some(part) = by_number.get(&number) else {
                        return S3Reply::Error {
                            code: "InvalidPart".into(),
                            message: format!("missing part {number}"),
                        };
                    };
                    if !etag_matches(&part.etag, &etag) {
                        return S3Reply::Error {
                            code: "InvalidPart".into(),
                            message: format!("etag mismatch for part {number}"),
                        };
                    }
                    picked.push(part.clone());
                }
                picked
            } else {
                return S3Reply::Error {
                    code: "MalformedXML".into(),
                    message: "invalid CompleteMultipartUpload".into(),
                };
            };

            let min = session.multipart_min_part;
            if selected.len() > 1 {
                for part in &selected[..selected.len() - 1] {
                    if part.size < min {
                        return S3Reply::Error {
                            code: "EntityTooSmall".into(),
                            message: format!("part {} below minimum {}", part.number, min),
                        };
                    }
                }
            }

            let total: u64 = selected.iter().map(|p| p.size).sum();
            if let Err(e) = session.limit_services.limits().check_value(total) {
                return S3Reply::Error {
                    code: "limit_exceeded".into(),
                    message: e.to_string(),
                };
            }
            let Some(upload) = session
                .multipart
                .write()
                .expect("multipart")
                .remove_for(upload_id, &session.namespace)
            else {
                return S3Reply::Error {
                    code: "NoSuchUpload".into(),
                    message: upload_id.into(),
                };
            };

            let mut etags = Vec::new();
            let part_ids: Vec<(u32, u64)> = selected.iter().map(|p| (p.number, p.size)).collect();
            for p in &selected {
                etags.push(p.etag.clone());
            }
            let mut meta = ObjectMeta::default();
            let etag = multipart_etag(&etags);
            meta.etag = etag.clone();
            let bucket = upload.bucket.clone();
            let key = upload.key.clone();
            let committed =
                publish_completed_object(session, &bucket, &key, meta, upload_id, &selected, total);
            match committed {
                S3Reply::OkHeaders(_) | S3Reply::Ok => {
                    match delete_persisted_upload(session, upload_id, &part_ids) {
                        Ok(()) => {
                            S3Reply::Xml(complete_multipart_upload_result(&bucket, &key, &etag))
                        }
                        Err(e) => e,
                    }
                }
                other => other,
            }
        }
        "ABORTMULTIPARTUPLOAD" => {
            let upload_id = args.first().copied().unwrap_or("");
            match load_upload(session, upload_id) {
                Ok(true) => {}
                Ok(false) => {
                    return S3Reply::Error {
                        code: "NoSuchUpload".into(),
                        message: upload_id.into(),
                    };
                }
                Err(e) => return e,
            }
            let upload = session
                .multipart
                .write()
                .expect("multipart")
                .get_for(upload_id, &session.namespace)
                .cloned();
            let Some(upload) = upload else {
                return S3Reply::Error {
                    code: "NoSuchUpload".into(),
                    message: upload_id.into(),
                };
            };
            let parts: Vec<(u32, u64)> = upload.parts.iter().map(|p| (p.number, p.size)).collect();
            match delete_persisted_upload(session, upload_id, &parts) {
                Ok(()) => {
                    session
                        .multipart
                        .write()
                        .expect("multipart")
                        .remove_for(upload_id, &session.namespace);
                    S3Reply::NoContent
                }
                Err(e) => e,
            }
        }
        "LISTPARTS" => {
            let upload_id = args.get(2).copied().unwrap_or("");
            match load_upload(session, upload_id) {
                Ok(true) => {}
                Ok(false) => {
                    return S3Reply::Error {
                        code: "NoSuchUpload".into(),
                        message: upload_id.into(),
                    };
                }
                Err(e) => return e,
            }
            let mut mp = session.multipart.write().expect("multipart");
            let Some(upload) = mp.get_for(upload_id, &session.namespace) else {
                return S3Reply::Error {
                    code: "NoSuchUpload".into(),
                    message: upload_id.into(),
                };
            };
            let parts: Vec<(u32, String)> = upload
                .parts
                .iter()
                .map(|p| (p.number, p.etag.clone()))
                .collect();
            S3Reply::Xml(list_parts_xml(upload_id, &parts))
        }
        "LISTMULTIPARTUPLOADS" => {
            let bucket = args.first().copied().unwrap_or("bucket");
            let prefix = args.get(1).copied().unwrap_or("");
            let max_uploads = parse_max_multipart_uploads(args.get(2).copied().unwrap_or(""));
            let key_marker = args.get(3).copied().unwrap_or("");
            let upload_id_marker = args.get(4).copied().unwrap_or("");
            let (page, is_truncated, next_key, next_id) =
                match collect_multipart_upload_page(
                    session,
                    bucket,
                    prefix,
                    max_uploads,
                    key_marker,
                    upload_id_marker,
                ) {
                    Ok(page) => page,
                    Err(e) => return e,
                };
            S3Reply::Xml(list_multipart_uploads_xml(
                bucket,
                &page,
                max_uploads,
                key_marker,
                upload_id_marker,
                is_truncated,
                next_key.as_deref(),
                next_id.as_deref(),
            ))
        }
        "DELETEOBJECTS" => {
            let bucket = args.first().copied().unwrap_or("bucket");
            let body = args.get(1).copied().unwrap_or("");
            let (keys, quiet) = parse_delete_keys(body);
            let mut deleted = Vec::new();
            let mut errors = Vec::new();
            for key in &keys {
                match dispatch(session, "DELETEOBJECT", &[bucket, key]) {
                    S3Reply::NoContent => deleted.push(key.as_str()),
                    S3Reply::Error { code, message } => {
                        errors.push((key.clone(), code, message));
                    }
                    other => {
                        errors.push((
                            key.clone(),
                            "InternalError".into(),
                            format!("unexpected delete reply: {other:?}"),
                        ));
                    }
                }
            }
            S3Reply::Xml(delete_objects_result_xml(&deleted, &errors, quiet))
        }
        "COPYOBJECT" => {
            let dest_bucket = args.first().copied().unwrap_or("bucket");
            let dest_key = args.get(1).copied().unwrap_or("key");
            let copy_source = args.get(2).copied().unwrap_or("");
            copy_object(
                session,
                dest_bucket,
                dest_key,
                copy_source,
                "COPY",
                &ObjectMeta::default(),
            )
        }
        "PRESIGNED" => S3Reply::Error {
            code: "NotImplemented".into(),
            message: "presigned dispatch internal".into(),
        },
        other => refuse(
            other,
            CompatError::CompatMustNot {
                protocol: ProtocolId::S3.as_str().into(),
                verb: other.into(),
            },
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_crud_and_multipart() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(Arc::clone(&cat));
        assert!(matches!(
            dispatch(&mut s, "CREATEBUCKET", &["bbb"]),
            S3Reply::Ok
        ));
        assert!(matches!(
            dispatch(&mut s, "PUTOBJECT", &["bbb", "k", "v"]),
            S3Reply::OkHeaders(_)
        ));
        match dispatch(&mut s, "GETOBJECT", &["bbb", "k"]) {
            S3Reply::Body(b) => assert_eq!(b.bytes, b"v"),
            other => panic!("{other:?}"),
        }
        let model = cat.read().unwrap().describe("demo", "bbb").unwrap().model;
        assert_eq!(model, spacestorage_types::L3Model::ObjectCollection);
        match dispatch(&mut s, "CREATEMULTIPARTUPLOAD", &["bbb", "m"]) {
            S3Reply::Xml(x) => assert!(x.contains("UploadId")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn delete_empty_bucket_ok() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(cat);
        assert!(matches!(
            dispatch(&mut s, "CREATEBUCKET", &["bbb"]),
            S3Reply::Ok
        ));
        assert!(matches!(
            dispatch(&mut s, "DELETEBUCKET", &["bbb"]),
            S3Reply::NoContent
        ));
    }

    #[test]
    fn versioning_must_not() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(cat);
        match dispatch(&mut s, "VERSIONING", &["b"]) {
            S3Reply::Error { code, .. } => assert_eq!(code, "compat_must_not"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn unbound_refused() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(cat);
        s.namespace_bound = false;
        match dispatch(&mut s, "PUTOBJECT", &["b", "k", "v"]) {
            S3Reply::Error { code, .. } => assert_eq!(code, "AccessDenied"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn invalid_bucket_name_on_create() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(cat);
        match dispatch(&mut s, "CREATEBUCKET", &["ab"]) {
            S3Reply::Error { code, .. } => assert_eq!(code, "InvalidBucketName"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn list_buckets_escapes_nonconforming_names() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(Arc::clone(&cat));
        let _ = dispatch(&mut s, "PUTOBJECT", &["ab", "k", "v"]);
        match dispatch(&mut s, "LISTBUCKETS", &[]) {
            S3Reply::Xml(x) => assert!(x.contains("x--6162"), "{x}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn multipart_ack_requires_durable_registry_write() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(Arc::clone(&cat));
        assert!(matches!(
            dispatch(&mut s, "CREATEBUCKET", &["bbb"]),
            S3Reply::Ok
        ));
        cat.write().expect("catalog").set_durable_hooks(
            Some(Arc::new(|_, _, key, _| {
                if key.starts_with("m/") {
                    Err("quorum not met".into())
                } else {
                    Ok(())
                }
            })),
            None,
        );
        match dispatch(&mut s, "CREATEMULTIPARTUPLOAD", &["bbb", "m"]) {
            S3Reply::Error { code, .. } => assert_eq!(code, "QuorumUnsatisfiable"),
            other => panic!("create must not ack an in-memory upload: {other:?}"),
        }
        match dispatch(&mut s, "LISTMULTIPARTUPLOADS", &["bbb"]) {
            S3Reply::Xml(x) => assert!(!x.contains("<Upload>"), "{x}"),
            other => panic!("{other:?}"),
        }

        cat.write().expect("catalog").set_durable_hooks(None, None);
        let init = dispatch(&mut s, "CREATEMULTIPARTUPLOAD", &["bbb", "m"]);
        let S3Reply::Xml(xml) = init else {
            panic!("{init:?}");
        };
        let upload_id = xml
            .split("<UploadId>")
            .nth(1)
            .and_then(|r| r.split("</UploadId>").next())
            .unwrap();
        cat.write().expect("catalog").set_durable_hooks(
            Some(Arc::new(|_, _, key, _| {
                if key.starts_with("m/") {
                    Err("quorum not met".into())
                } else {
                    Ok(())
                }
            })),
            None,
        );
        match dispatch(&mut s, "UPLOADPART", &[upload_id, "1", "hello"]) {
            S3Reply::Error { code, .. } => assert_eq!(code, "QuorumUnsatisfiable"),
            other => panic!("upload part must not ack: {other:?}"),
        }
        match dispatch(&mut s, "LISTPARTS", &["bbb", "m", upload_id]) {
            S3Reply::Xml(x) => assert!(!x.contains("<PartNumber>"), "{x}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn multipart_complete_reads_stored_pieces() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(Arc::clone(&cat)).with_multipart_limits(1, 100);
        assert!(matches!(
            dispatch(&mut s, "CREATEBUCKET", &["bbb"]),
            S3Reply::Ok
        ));
        let init = dispatch(&mut s, "CREATEMULTIPARTUPLOAD", &["bbb", "obj"]);
        let S3Reply::Xml(xml) = init else {
            panic!("{init:?}");
        };
        let upload_id = xml
            .split("<UploadId>")
            .nth(1)
            .and_then(|r| r.split("</UploadId>").next())
            .unwrap()
            .to_string();
        let big = vec![b'a'; crate::stream::CHUNK_WINDOW + 3];
        let part = dispatch(
            &mut s,
            "UPLOADPART",
            &[&upload_id, "1", std::str::from_utf8(&big).unwrap()],
        );
        assert!(matches!(part, S3Reply::OkHeaders(_)), "{part:?}");
        let snap = s
            .multipart
            .read()
            .unwrap()
            .uploads_snapshot(&upload_id)
            .unwrap();
        assert_eq!(snap.parts[0].size, big.len() as u64);
        let meta = crate::multipart::MultipartRegistry::encode_meta(&upload_id, &snap);
        assert!(meta.len() < 512, "registry must not embed the part body");
        let done = dispatch(&mut s, "COMPLETEMULTIPARTUPLOAD", &[&upload_id, ""]);
        assert!(matches!(done, S3Reply::Xml(_)), "{done:?}");
        match dispatch(&mut s, "GETOBJECT", &["bbb", "obj"]) {
            S3Reply::ChunkedObject {
                bucket,
                staging,
                total,
                chunk_count,
                ..
            } => {
                assert_eq!(total, big.len() as u64);
                let mut got = Vec::new();
                for index in 0..chunk_count {
                    got.extend(read_staged_chunk(&mut s, &bucket, &staging, index).expect("chunk"));
                }
                assert_eq!(got, big);
            }
            other => panic!("large complete must publish stored pieces: {other:?}"),
        }
    }

    #[test]
    fn get_and_head_fail_closed_on_read_quorum() {
        use spacestorage_query::options::Sourced;
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(Arc::clone(&cat));
        assert!(matches!(
            dispatch(&mut s, "PUTOBJECT", &["bbb", "k", "abc"]),
            S3Reply::OkHeaders(_)
        ));
        match dispatch(&mut s, "GETOBJECT", &["bbb", "k"]) {
            S3Reply::Body(b) => assert_eq!(b.bytes, b"abc"),
            other => panic!("{other:?}"),
        }
        match dispatch(&mut s, "HEADOBJECT", &["bbb", "k"]) {
            S3Reply::Head { content_length, .. } => assert_eq!(content_length, 3),
            other => panic!("{other:?}"),
        }
        s.query_options.quorum_read = Sourced::Session("TWO".into());
        for verb in ["GETOBJECT", "HEADOBJECT"] {
            match dispatch(&mut s, verb, &["bbb", "k"]) {
                S3Reply::Error { code, .. } => assert_eq!(code, "QuorumUnsatisfiable", "{verb}"),
                other => panic!("{verb} must not answer from local catalog: {other:?}"),
            }
        }
    }

    #[test]
    fn list_fails_closed_on_quorum_and_point_errors() {
        use spacestorage_query::options::Sourced;
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(Arc::clone(&cat));
        assert!(matches!(
            dispatch(&mut s, "PUTOBJECT", &["bbb", "k", "abc"]),
            S3Reply::OkHeaders(_)
        ));
        match dispatch(&mut s, "LISTOBJECTS", &["bbb", ""]) {
            S3Reply::Xml(x) => assert!(x.contains("<Size>3</Size>"), "{x}"),
            other => panic!("{other:?}"),
        }
        s.query_options.quorum_read = Sourced::Session("TWO".into());
        for verb in ["LISTOBJECTS", "LISTOBJECTSV2"] {
            match dispatch(&mut s, verb, &["bbb", ""]) {
                S3Reply::Error { code, .. } => assert_eq!(code, "QuorumUnsatisfiable", "{verb}"),
                other => panic!("{verb} must fail closed: {other:?}"),
            }
        }
        s.query_options.quorum_read = Sourced::BuiltIn("ONE".into());
        s.query_options.timeout = Sourced::Session(std::time::Duration::ZERO);
        match dispatch(&mut s, "LISTOBJECTSV2", &["bbb", ""]) {
            S3Reply::Error { .. } => {}
            S3Reply::Xml(x) => panic!("point error must not become a zero-size key: {x}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn object_key_exists_fails_closed() {
        use spacestorage_query::options::Sourced;
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(Arc::clone(&cat));
        assert!(matches!(
            dispatch(&mut s, "PUTOBJECT", &["bbb", "k", "keep"]),
            S3Reply::OkHeaders(_)
        ));
        s.query_options.timeout = Sourced::Session(std::time::Duration::ZERO);
        match s.object_key_exists("bbb", "k") {
            Err(S3Reply::Error { .. }) => {}
            other => panic!("exec error must not look like a missing key: {other:?}"),
        }
        s.query_options.timeout = Sourced::BuiltIn(std::time::Duration::from_secs(30));
        s.query_options.quorum_read = Sourced::Session("TWO".into());
        match s.object_key_exists("bbb", "absent") {
            Err(S3Reply::Error { code, .. }) => assert_eq!(code, "QuorumUnsatisfiable"),
            other => panic!("unmet read quorum must not report the key absent: {other:?}"),
        }
    }

    #[test]
    fn delete_object_does_not_ack_failed_exec() {
        use spacestorage_query::options::Sourced;
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(Arc::clone(&cat));
        assert!(matches!(
            dispatch(&mut s, "PUTOBJECT", &["bbb", "k", "keep"]),
            S3Reply::OkHeaders(_)
        ));
        s.query_options.timeout = Sourced::Session(std::time::Duration::ZERO);
        match dispatch(&mut s, "DELETEOBJECT", &["bbb", "k"]) {
            S3Reply::Error { .. } => {}
            S3Reply::NoContent => panic!("failed durable delete must not be acknowledged"),
            other => panic!("{other:?}"),
        }
        s.query_options.timeout = Sourced::BuiltIn(std::time::Duration::from_secs(30));
        match dispatch(&mut s, "GETOBJECT", &["bbb", "k"]) {
            S3Reply::Body(b) => assert_eq!(b.bytes, b"keep"),
            other => panic!("key must survive the failed delete: {other:?}"),
        }
        assert!(matches!(
            dispatch(&mut s, "DELETEOBJECT", &["bbb", "k"]),
            S3Reply::NoContent
        ));
        match dispatch(&mut s, "GETOBJECT", &["bbb", "k"]) {
            S3Reply::Error { code, .. } => assert_eq!(code, "NoSuchKey"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn delete_bucket_does_not_ack_failed_exec() {
        use spacestorage_query::options::Sourced;
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(Arc::clone(&cat));
        assert!(matches!(
            dispatch(&mut s, "CREATEBUCKET", &["bbb"]),
            S3Reply::Ok
        ));
        s.query_options.timeout = Sourced::Session(std::time::Duration::ZERO);
        match dispatch(&mut s, "DELETEBUCKET", &["bbb"]) {
            S3Reply::Error { .. } => {}
            S3Reply::NoContent => panic!("failed durable drop must not be acknowledged"),
            other => panic!("{other:?}"),
        }
        assert!(s.bucket_exists("bbb"));
    }

    #[test]
    fn delete_objects_surfaces_failed_exec() {
        use spacestorage_query::options::Sourced;
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(Arc::clone(&cat));
        assert!(matches!(
            dispatch(&mut s, "PUTOBJECT", &["bbb", "k", "keep"]),
            S3Reply::OkHeaders(_)
        ));
        s.query_options.timeout = Sourced::Session(std::time::Duration::ZERO);
        let body = "<Delete><Object><Key>k</Key></Object></Delete>";
        match dispatch(&mut s, "DELETEOBJECTS", &["bbb", body]) {
            S3Reply::Xml(x) => {
                assert!(
                    !x.contains("<Deleted>"),
                    "failed key must not be listed deleted: {x}"
                );
                assert!(x.contains("<Error>"), "{x}");
                assert!(x.contains("<Key>k</Key>"), "{x}");
            }
            other => panic!("{other:?}"),
        }
        s.query_options.timeout = Sourced::BuiltIn(std::time::Duration::from_secs(30));
        match dispatch(&mut s, "GETOBJECT", &["bbb", "k"]) {
            S3Reply::Body(b) => assert_eq!(b.bytes, b"keep"),
            other => panic!("key must survive failed batch delete: {other:?}"),
        }
    }

    #[test]
    fn abort_multipart_does_not_ack_failed_registry_delete() {
        use spacestorage_query::options::Sourced;
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(Arc::clone(&cat)).with_multipart_limits(1, 100);
        assert!(matches!(
            dispatch(&mut s, "CREATEBUCKET", &["bbb"]),
            S3Reply::Ok
        ));
        let init = dispatch(&mut s, "CREATEMULTIPARTUPLOAD", &["bbb", "obj"]);
        let S3Reply::Xml(xml) = init else {
            panic!("{init:?}");
        };
        let upload_id = xml
            .split("<UploadId>")
            .nth(1)
            .and_then(|r| r.split("</UploadId>").next())
            .unwrap()
            .to_string();
        s.query_options.timeout = Sourced::Session(std::time::Duration::ZERO);
        match dispatch(&mut s, "ABORTMULTIPARTUPLOAD", &[&upload_id]) {
            S3Reply::Error { .. } => {}
            S3Reply::NoContent => panic!("failed durable abort must not be acknowledged"),
            other => panic!("{other:?}"),
        }
        assert!(
            s.multipart
                .write()
                .unwrap()
                .get_for(&upload_id, &s.namespace)
                .is_some(),
            "in-memory upload must remain when durable abort failed"
        );
    }

    #[test]
    fn multipart_list_and_load_fail_closed() {
        use spacestorage_query::options::Sourced;
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(Arc::clone(&cat)).with_multipart_limits(1, 100);
        assert!(matches!(
            dispatch(&mut s, "CREATEBUCKET", &["bbb"]),
            S3Reply::Ok
        ));
        let init = dispatch(&mut s, "CREATEMULTIPARTUPLOAD", &["bbb", "obj"]);
        let S3Reply::Xml(xml) = init else {
            panic!("{init:?}");
        };
        let upload_id = xml
            .split("<UploadId>")
            .nth(1)
            .and_then(|r| r.split("</UploadId>").next())
            .unwrap()
            .to_string();
        s.multipart
            .write()
            .unwrap()
            .remove_for(&upload_id, &s.namespace);
        s.query_options.quorum_read = Sourced::Session("TWO".into());
        match dispatch(&mut s, "LISTPARTS", &["bbb", "obj", &upload_id]) {
            S3Reply::Error { code, .. } => assert_eq!(code, "QuorumUnsatisfiable"),
            other => panic!("LISTPARTS must fail closed: {other:?}"),
        }
        s.query_options.quorum_read = Sourced::BuiltIn("ONE".into());
        s.query_options.timeout = Sourced::Session(std::time::Duration::ZERO);
        match dispatch(&mut s, "LISTPARTS", &["bbb", "obj", &upload_id]) {
            S3Reply::Error { code, .. } if code == "NoSuchUpload" => {
                panic!("point error must not masquerade as NoSuchUpload")
            }
            S3Reply::Error { .. } => {}
            other => panic!("LISTPARTS must fail closed: {other:?}"),
        }
        s.query_options.timeout = Sourced::BuiltIn(std::time::Duration::from_secs(30));
        match dispatch(&mut s, "LISTMULTIPARTUPLOADS", &["bbb"]) {
            S3Reply::Xml(x) if x.contains(&upload_id) => {}
            S3Reply::Xml(x) => panic!("durable upload must be listed after reload: {x}"),
            other => panic!("{other:?}"),
        }
    }

    /// `030` T076: handler `dispatch_async` reaches the async query path for writes.
    #[tokio::test]
    async fn dispatch_async_putobject_reaches_async_query_path() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(Arc::clone(&cat));
        let reply = dispatch_async(&mut s, "PUTOBJECT", &["bbb", "w", "bytes"]).await;
        assert!(matches!(reply, S3Reply::OkHeaders(_)), "{reply:?}");
    }

    struct RecordingCommit {
        requests: std::sync::Mutex<Vec<spacestorage_commit::CommitRequest>>,
    }

    impl RecordingCommit {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                requests: std::sync::Mutex::new(Vec::new()),
            })
        }
    }

    #[async_trait::async_trait]
    impl CommitService for RecordingCommit {
        async fn commit(
            &self,
            req: spacestorage_commit::CommitRequest,
        ) -> Result<spacestorage_commit::Committed, spacestorage_commit::CommitError> {
            self.requests.lock().expect("requests").push(req);
            Ok(spacestorage_commit::Committed {
                container_id: spacestorage_types::container_id_for("demo", "obj"),
                key: b"k".to_vec(),
                version: spacestorage_commit::CommittedVersion {
                    op_id: uuid::Uuid::from_u128(1),
                    hlc: spacestorage_commit::HlcStamp {
                        domain_id: "lab".into(),
                        physical_micros: 1,
                        logical: 0,
                        node_id: uuid::Uuid::from_u128(1),
                    },
                    tombstone: false,
                    token: None,
                },
                durable_acks: 1,
                required: 1,
                non_durable_acks: 0,
                applied_level: spacestorage_commit::QuorumLevel::One,
                crash_durable: true,
                interim: spacestorage_commit::Interim::None,
                idempotent_replay: false,
                attempts: 1,
            })
        }

        async fn read_point(
            &self,
            _req: spacestorage_commit::ReadRequest,
        ) -> Result<spacestorage_commit::ReadResult, spacestorage_commit::CommitError> {
            Err(spacestorage_commit::CommitError::ContainerNotFound)
        }

        async fn replica_view(
            &self,
            _namespace: &str,
            _container: &str,
        ) -> Result<spacestorage_commit::ReplicaView, spacestorage_commit::CommitError> {
            Err(spacestorage_commit::CommitError::ContainerNotFound)
        }

        async fn create_container(
            &self,
            _def: spacestorage_types::ContainerDefinitionRecord,
        ) -> Result<spacestorage_types::ContainerId, spacestorage_commit::CommitError> {
            Err(spacestorage_commit::CommitError::ContainerNotFound)
        }

        async fn drop_container(
            &self,
            _namespace: &str,
            _container: &str,
        ) -> Result<(), spacestorage_commit::CommitError> {
            Err(spacestorage_commit::CommitError::ContainerNotFound)
        }
    }

    /// `030` T076: synchronous `exec` refuses a persistent write when commit is wired.
    #[test]
    fn exec_refuses_persistent_write_when_commit_is_wired() {
        use spacestorage_types::{L3Model, StorageModeChoice, container_id_for};
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        cat.write()
            .expect("catalog")
            .restore_container(
                container_id_for("demo", "obj"),
                "demo",
                "obj",
                L3Model::ObjectCollection,
                StorageModeChoice::Persistent,
                None,
            )
            .expect("container");
        let mut s = SessionState::demo(Arc::clone(&cat))
            .with_commit(RecordingCommit::new() as Arc<dyn CommitService>);
        match s.test_exec(LogicalRequest::Object {
            container: "obj".into(),
            key: "k".into(),
            bytes: b"x".to_vec(),
        }) {
            Err(S3Reply::Error { message, .. }) => {
                assert!(
                    message.contains("commit_requires_async"),
                    "unexpected refusal: {message}"
                );
            }
            other => panic!("expected sync exec refusal, got {other:?}"),
        }
    }

    /// `030` T076: durable `PUTOBJECT` reaches `exec_async` and the commit service.
    #[tokio::test(flavor = "multi_thread")]
    async fn put_object_bytes_records_commit_when_service_is_wired() {
        use spacestorage_types::{L3Model, StorageModeChoice, container_id_for};
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        cat.write()
            .expect("catalog")
            .restore_container(
                container_id_for("demo", "obj"),
                "demo",
                "obj",
                L3Model::ObjectCollection,
                StorageModeChoice::Persistent,
                None,
            )
            .expect("container");
        let commit = RecordingCommit::new();
        let mut s = SessionState::demo(Arc::clone(&cat));
        s.commit = Some(Arc::clone(&commit) as Arc<dyn CommitService>);
        assert!(matches!(
            put_object_with_meta_async(
                &mut s,
                "obj",
                "k",
                b"payload".to_vec(),
                ObjectMeta::default()
            )
            .await,
            S3Reply::OkHeaders(_)
        ));
        assert_eq!(commit.requests.lock().expect("requests").len(), 1);
    }

    #[test]
    fn durable_writing_verbs_are_classified_write() {
        use spacestorage_authz::Verb;
        for verb in [
            "PUTOBJECT",
            "DELETEOBJECT",
            "DELETEOBJECTS",
            "UPLOADPART",
            "COMPLETEMULTIPARTUPLOAD",
            "CREATEMULTIPARTUPLOAD",
            "COPYOBJECT",
            "PUTOBJECTTAGGING",
            "DELETEOBJECTTAGGING",
        ] {
            assert_eq!(
                grant_for(verb),
                Verb::WRITE,
                "{verb} must route through the durable write path"
            );
        }
        assert_eq!(grant_for("DELETEBUCKET"), Verb::DROP);
        assert_eq!(grant_for("CREATEBUCKET"), Verb::CREATE);
    }
    /// `031` FR-027: `ListMultipartUploads` honors `max-uploads` and markers.
    #[test]
    fn list_multipart_uploads_pages_with_truncation() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(Arc::clone(&cat));
        assert!(matches!(
            dispatch(&mut s, "CREATEBUCKET", &["mpulist"]),
            S3Reply::Ok
        ));
        for i in 0..12 {
            let key = format!("obj{i:02}");
            match dispatch(&mut s, "CREATEMULTIPARTUPLOAD", &["mpulist", &key]) {
                S3Reply::Xml(_) => {}
                other => panic!("init {i}: {other:?}"),
            }
        }
        let page1 = match dispatch(&mut s, "LISTMULTIPARTUPLOADS", &["mpulist", "", "2"]) {
            S3Reply::Xml(xml) => xml,
            other => panic!("{other:?}"),
        };
        assert_eq!(page1.matches("<Upload>").count(), 2, "{page1}");
        assert!(page1.contains("<IsTruncated>true</IsTruncated>"), "{page1}");
        let next_key = page1
            .split("<NextKeyMarker>")
            .nth(1)
            .and_then(|rest| rest.split("</NextKeyMarker>").next())
            .expect("next key marker");
        let next_id = page1
            .split("<NextUploadIdMarker>")
            .nth(1)
            .and_then(|rest| rest.split("</NextUploadIdMarker>").next())
            .expect("next upload id marker");
        let page2 = match dispatch(
            &mut s,
            "LISTMULTIPARTUPLOADS",
            &["mpulist", "", "2", next_key, next_id],
        ) {
            S3Reply::Xml(xml) => xml,
            other => panic!("{other:?}"),
        };
        assert_eq!(page2.matches("<Upload>").count(), 2, "{page2}");
        assert!(!page2.contains(&format!("<Key>{next_key}</Key>")), "{page2}");

        fn upload_keys_in_list_multipart_xml(xml: &str) -> Vec<String> {
            let mut keys = Vec::new();
            for cap in xml.match_indices("<Upload><Key>") {
                let after = &xml[cap.0 + "<Upload><Key>".len()..];
                let key = after
                    .split("</Key>")
                    .next()
                    .expect("closed Upload Key tag")
                    .to_string();
                keys.push(key);
            }
            keys
        }

        let mut seen = std::collections::BTreeSet::new();
        let mut xml = page1;
        loop {
            for key in upload_keys_in_list_multipart_xml(&xml) {
                seen.insert(key);
            }
            if !xml.contains("<IsTruncated>true</IsTruncated>") {
                break;
            }
            let key_marker = xml
                .split("<NextKeyMarker>")
                .nth(1)
                .and_then(|rest| rest.split("</NextKeyMarker>").next())
                .expect("next key marker on truncated page")
                .to_string();
            let upload_id_marker = xml
                .split("<NextUploadIdMarker>")
                .nth(1)
                .and_then(|rest| rest.split("</NextUploadIdMarker>").next())
                .expect("next upload id marker on truncated page")
                .to_string();
            xml = match dispatch(
                &mut s,
                "LISTMULTIPARTUPLOADS",
                &[
                    "mpulist",
                    "",
                    "2",
                    key_marker.as_str(),
                    upload_id_marker.as_str(),
                ],
            ) {
                S3Reply::Xml(next) => next,
                other => panic!("continuation: {other:?}"),
            };
        }
        let expected: std::collections::BTreeSet<_> =
            (0..12).map(|i| format!("obj{i:02}")).collect();
        assert_eq!(seen, expected, "full walk must return every upload once");
    }

    /// `031` FR-024 / INV-006 / SC-014: S3 LIST pages the ordered row map with
    /// an exact continuation token, skips hidden control rows without consuming
    /// a page slot, and applies prefix filtering across pages.
    #[test]
    fn list_objects_v2_pages_without_gaps_and_skips_hidden_control_rows() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(Arc::clone(&cat));
        assert!(matches!(
            dispatch(&mut s, "CREATEBUCKET", &["bbb"]),
            S3Reply::Ok
        ));
        for key in ["p/a", "p/b", "p/c", "q/a"] {
            assert!(matches!(
                dispatch(&mut s, "PUTOBJECT", &["bbb", key, "x"]),
                S3Reply::OkHeaders(_)
            ));
        }
        {
            let mut c = cat.write().unwrap();
            let id = c.describe("demo", "bbb").unwrap().id;
            c.put(id, "\0opts", b"internal".to_vec()).unwrap();
        }

        let page1 = match dispatch(&mut s, "LISTOBJECTSV2", &["bbb", "p/", "2"]) {
            S3Reply::Xml(xml) => xml,
            other => panic!("{other:?}"),
        };
        assert!(page1.contains("<Key>p/a</Key>"), "{page1}");
        assert!(page1.contains("<Key>p/b</Key>"), "{page1}");
        assert!(!page1.contains("<Key>p/c</Key>"), "{page1}");
        assert!(!page1.contains("\0opts"), "{page1}");
        assert!(page1.contains("<IsTruncated>true</IsTruncated>"), "{page1}");
        assert!(
            page1.contains("<NextContinuationToken>p/b</NextContinuationToken>"),
            "{page1}"
        );

        let page2 = match dispatch(
            &mut s,
            "LISTOBJECTSV2",
            &["bbb", "p/", "2", "p/b"],
        ) {
            S3Reply::Xml(xml) => xml,
            other => panic!("{other:?}"),
        };
        assert!(page2.contains("<Key>p/c</Key>"), "{page2}");
        assert!(!page2.contains("<Key>p/b</Key>"), "{page2}");
        assert!(!page2.contains("<Key>p/a</Key>"), "{page2}");
        assert!(page2.contains("<IsTruncated>false</IsTruncated>"), "{page2}");
        assert!(!page2.contains("NextContinuationToken"), "{page2}");

        // Hidden control record alone must not turn an empty bucket into a
        // truncated or non-empty page.
        assert!(matches!(
            dispatch(&mut s, "CREATEBUCKET", &["empty"]),
            S3Reply::Ok
        ));
        {
            let mut c = cat.write().unwrap();
            let id = c.describe("demo", "empty").unwrap().id;
            c.put(id, "\0opts", b"internal".to_vec()).unwrap();
        }
        let empty = match dispatch(&mut s, "LISTOBJECTSV2", &["empty", "", "2"]) {
            S3Reply::Xml(xml) => xml,
            other => panic!("{other:?}"),
        };
        assert!(empty.contains("<IsTruncated>false</IsTruncated>"), "{empty}");
        assert!(!empty.contains("\0opts"), "{empty}");
    }

    /// `031` SC-014: delimiter LIST continuation must not repeat a CommonPrefix.
    /// `max-keys` counts listing results, and the token resumes after the keys
    /// consumed by the previous prefix group.
    #[test]
    fn list_objects_v2_delimiter_continuation_does_not_repeat_prefix() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(Arc::clone(&cat));
        assert!(matches!(
            dispatch(&mut s, "CREATEBUCKET", &["bbb"]),
            S3Reply::Ok
        ));
        for key in ["a/1", "a/2", "b/1", "c"] {
            assert!(matches!(
                dispatch(&mut s, "PUTOBJECT", &["bbb", key, "x"]),
                S3Reply::OkHeaders(_)
            ));
        }
        let page1 = match dispatch(
            &mut s,
            "LISTOBJECTSV2",
            &["bbb", "", "1", "", "/"],
        ) {
            S3Reply::Xml(xml) => xml,
            other => panic!("{other:?}"),
        };
        assert!(page1.contains("<Prefix>a/</Prefix>"), "{page1}");
        assert!(!page1.contains("<Prefix>b/</Prefix>"), "{page1}");
        assert!(!page1.contains("<Key>c</Key>"), "{page1}");
        assert!(page1.contains("<IsTruncated>true</IsTruncated>"), "{page1}");
        let token = page1
            .split("<NextContinuationToken>")
            .nth(1)
            .and_then(|rest| rest.split("</NextContinuationToken>").next())
            .unwrap_or_else(|| panic!("missing continuation: {page1}"));
        assert_eq!(token, "a/2", "token must resume after the prefix group: {page1}");

        let page2 = match dispatch(
            &mut s,
            "LISTOBJECTSV2",
            &["bbb", "", "1", token, "/"],
        ) {
            S3Reply::Xml(xml) => xml,
            other => panic!("{other:?}"),
        };
        assert!(page2.contains("<Prefix>b/</Prefix>"), "{page2}");
        assert!(!page2.contains("<Prefix>a/</Prefix>"), "{page2}");
        assert!(page2.contains("<IsTruncated>true</IsTruncated>"), "{page2}");
        let token2 = page2
            .split("<NextContinuationToken>")
            .nth(1)
            .and_then(|rest| rest.split("</NextContinuationToken>").next())
            .unwrap_or_else(|| panic!("missing continuation: {page2}"));

        let page3 = match dispatch(
            &mut s,
            "LISTOBJECTSV2",
            &["bbb", "", "1", token2, "/"],
        ) {
            S3Reply::Xml(xml) => xml,
            other => panic!("{other:?}"),
        };
        assert!(page3.contains("<Key>c</Key>"), "{page3}");
        assert!(!page3.contains("<Prefix>a/</Prefix>"), "{page3}");
        assert!(!page3.contains("<Prefix>b/</Prefix>"), "{page3}");
        assert!(page3.contains("<IsTruncated>false</IsTruncated>"), "{page3}");
        assert!(!page3.contains("NextContinuationToken"), "{page3}");
    }

}
