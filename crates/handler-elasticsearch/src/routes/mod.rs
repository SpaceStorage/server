//! Increment-1 route handlers (`T061`–`T063b`).
//!
//! The prefix tree in [`crate::router`] resolves a path and gates the verb; this
//! module owns what each route does. A handler never invents data: it calls the
//! engine, maps a [`SearchError`] onto the documented [`HttpError`] envelope and
//! returns a [`RouteReply`] the connection loop frames.
//!
//! Nothing here reads the clock, the filesystem or a constant shard row; the
//! only source of truth is [`IndexEngine`] plus the configured version band.

pub mod analyze;
pub mod cat;
pub mod cluster;
pub mod document;
pub mod index;
pub mod index_admin;
pub mod ingest;
pub mod lifecycle;
pub mod pipeline;
pub mod root;
pub mod script;
pub mod search;
pub mod security;
pub mod snapshot;
pub mod sql;
pub mod task;
pub mod template;

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::Value;
use spacestorage_search::index::{IndexEngine, OpType, RefreshPolicy, VersionType, WriteParams};

use crate::dispatch::SessionState;
use crate::http::errors::HttpError;
use crate::http::response::Body;
use crate::router::QueryParams;

/// One resolved route, independent of the path that produced it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteId {
    Info,
    Cat,
    CatIndices,
    CatShards,
    CatNodes,
    CatHealth,
    CatAliases,
    CatTemplates,
    CatCount,
    CatSegments,
    CatAllocation,
    CatFielddata,
    CatMaster,
    CatNodeAttrs,
    CatPendingTasks,
    CatPlugins,
    CatRecovery,
    CatRepositories,
    CatSnapshots,
    CatThreadPool,
    ClusterHealth,
    ClusterState,
    ClusterStats,
    ClusterReroute,
    ClusterAllocationExplain,
    ClusterSettingsGet,
    ClusterSettingsPut,
    Nodes,
    NodesStats,
    NodesHotThreads,
    NodesPlugins,
    TaskList,
    TaskGet,
    TaskCancel,
    SecurityRoles,
    SecurityRoleGet,
    SecurityRoleMappings,
    SecurityUsers,
    SecurityAccount,
    SecurityAudit,
    Plugins,
    CreateIndex,
    GetIndex,
    DeleteIndex,
    MappingGet,
    MappingPut,
    MappingFieldGet,
    IndexDoc,
    CreateDoc,
    GetDoc,
    DeleteDoc,
    UpdateDoc,
    Mget,
    Bulk,
    Search,
    SearchScroll,
    PitOpen,
    PitClose,
    Count,
    Msearch,
    FieldCaps,
    ValidateQuery,
    SearchShards,
    CacheClear,
    Refresh,
    RefreshAll,
    Flush,
    FlushAll,
    DeleteByQuery,
    UpdateByQuery,
    Analyze,
    Aliases,
    AliasGet,
    AliasPut,
    AliasDelete,
    SettingsGet,
    SettingsPut,
    OpenIndex,
    CloseIndex,
    ForceMerge,
    Stats,
    Segments,
    Recovery,
    ResolveIndex,
    IndexTemplatePut,
    IndexTemplateGet,
    IndexTemplateDelete,
    IndexTemplateSimulate,
    IndexTemplateSimulateIndex,
    ComponentTemplatePut,
    ComponentTemplateGet,
    ComponentTemplateDelete,
    SnapshotRepositories,
    SnapshotRepositoryPut,
    SnapshotRepositoryGet,
    SnapshotRepositoryDelete,
    SnapshotRepositoryVerify,
    SnapshotCreate,
    SnapshotGet,
    SnapshotAll,
    SnapshotDelete,
    SnapshotRestore,
    DataStreamCreate,
    DataStreamGet,
    DataStreamDelete,
    DataStreamRollover,
    DataStreamStats,
    Rollover,
    IsmPolicyPut,
    IsmPolicyGet,
    IsmPolicyDelete,
    IsmAdd,
    IsmRemove,
    IsmExplain,
    IsmRetry,
    IlmPolicyPut,
    IlmPolicyGet,
    IlmPolicyDelete,
    IlmExplain,
    IlmStatus,
    IlmStart,
    IlmStop,
    IngestPipelineList,
    IngestPipelineGet,
    IngestPipelinePut,
    IngestPipelineDelete,
    IngestSimulate,
    NodesIngest,
    ScriptPut,
    ScriptGet,
    ScriptDelete,
    ScriptExecute,
    Sql,
    SqlExplain,
    SqlClose,
    Ppl,
    PplExplain,
    Reindex,
    SearchPipelineList,
    SearchPipelineGet,
    SearchPipelinePut,
    SearchPipelineDelete,
    TransformList,
    TransformGet,
    TransformPut,
    TransformDelete,
    TransformStart,
    TransformStop,
    TransformExplain,
    TransformStats,
    TransformStatsAll,
    RemoteInfo,
    Clusters,
}

/// Everything one handler is allowed to see. The session is borrowed mutably so
/// a route can bind the namespace/quota the way the old loop did; the engine is
/// an owned `Arc` clone so no borrow outlives the dispatch call.
pub struct RouteContext<'a> {
    pub session: &'a mut SessionState,
    pub engine: Arc<IndexEngine>,
    pub method: &'a str,
    pub query: &'a QueryParams,
    pub params: &'a BTreeMap<&'static str, String>,
    pub body: &'a [u8],
    /// The task's cancellation token (`T186`); a route that can wait polls it so
    /// `_tasks/{id}/_cancel` stops the work instead of running to its deadline.
    pub cancel: Option<&'a spacestorage_query::CancelToken>,
}

/// The route result before `pretty`/`filter_path`/framing.
#[derive(Debug, Clone, PartialEq)]
pub struct RouteReply {
    pub status: u16,
    pub body: Body,
    pub headers: Vec<(String, String)>,
}

impl RouteReply {
    pub fn json(status: u16, value: Value) -> Self {
        Self {
            status,
            body: Body::Json(value),
            headers: Vec::new(),
        }
    }

    pub fn text(status: u16, text: impl Into<String>) -> Self {
        Self {
            status,
            body: Body::Text(text.into()),
            headers: Vec::new(),
        }
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

/// Render one refusal with the documented envelope (`contracts/…` §1.4).
pub fn error_reply(error: HttpError, query: &QueryParams) -> RouteReply {
    RouteReply {
        status: error.status,
        body: Body::Json(error.envelope(query.error_trace())),
        headers: error.headers.clone(),
    }
}

/// Run one resolved route.
pub async fn dispatch(id: RouteId, mut context: RouteContext<'_>) -> Result<RouteReply, HttpError> {
    match id {
        RouteId::Info => root::info(&context),
        RouteId::Cat => cat::cat(&context),
        RouteId::CatIndices => cat::cat_indices(&context),
        RouteId::CatShards => cluster::cat_kind(&context, cluster::CatKind::Shards),
        RouteId::CatNodes => cluster::cat_kind(&context, cluster::CatKind::Nodes),
        RouteId::CatHealth => cluster::cat_kind(&context, cluster::CatKind::Health),
        RouteId::CatAliases => cluster::cat_kind(&context, cluster::CatKind::Aliases),
        RouteId::CatTemplates => cluster::cat_kind(&context, cluster::CatKind::Templates),
        RouteId::CatCount => cluster::cat_kind(&context, cluster::CatKind::Count),
        RouteId::CatSegments => cluster::cat_kind(&context, cluster::CatKind::Segments),
        RouteId::CatAllocation => cluster::cat_kind(&context, cluster::CatKind::Allocation),
        RouteId::CatFielddata => cluster::cat_kind(&context, cluster::CatKind::Fielddata),
        RouteId::CatMaster => cluster::cat_kind(&context, cluster::CatKind::Master),
        RouteId::CatNodeAttrs => cluster::cat_kind(&context, cluster::CatKind::NodeAttrs),
        RouteId::CatPendingTasks => cluster::cat_kind(&context, cluster::CatKind::PendingTasks),
        RouteId::CatPlugins => cluster::cat_kind(&context, cluster::CatKind::Plugins),
        RouteId::CatRecovery => cluster::cat_kind(&context, cluster::CatKind::Recovery),
        RouteId::CatRepositories => cluster::cat_kind(&context, cluster::CatKind::Repositories),
        RouteId::CatSnapshots => cluster::cat_kind(&context, cluster::CatKind::Snapshots),
        RouteId::CatThreadPool => cluster::cat_kind(&context, cluster::CatKind::ThreadPool),
        RouteId::ClusterHealth => cluster::health(&context).await,
        RouteId::ClusterState => cluster::state(&context),
        RouteId::ClusterStats => cluster::stats(&context),
        RouteId::ClusterReroute => cluster::reroute(&mut context).await,
        RouteId::ClusterAllocationExplain => cluster::allocation_explain(&context),
        RouteId::ClusterSettingsGet => cluster::settings_get(&context),
        RouteId::ClusterSettingsPut => cluster::settings_put(&context),
        RouteId::Nodes => cluster::nodes(&context),
        RouteId::NodesStats => cluster::nodes_stats(&context),
        RouteId::NodesPlugins => cluster::nodes_plugins(&context),
        RouteId::NodesHotThreads => cluster::hot_threads(&context),
        RouteId::TaskList => task::list(&context),
        RouteId::TaskGet => task::get(&context),
        RouteId::TaskCancel => task::cancel(&context),
        RouteId::SecurityRoles => security::roles(&context),
        RouteId::SecurityRoleGet => security::role(&context),
        RouteId::SecurityRoleMappings => security::role_mappings(&context),
        RouteId::SecurityUsers => security::users(&context),
        RouteId::SecurityAccount => security::account(&context),
        RouteId::SecurityAudit => security::audit(&context),
        RouteId::Plugins => cluster::plugins(&context),
        RouteId::CreateIndex => index::create(&context).await,
        RouteId::GetIndex => index::get(&context),
        RouteId::DeleteIndex => index::delete(&context),
        RouteId::MappingGet => index::mapping_get(&context),
        RouteId::MappingPut => index::mapping_put(&context),
        RouteId::MappingFieldGet => index::mapping_field(&context),
        RouteId::IndexDoc => document::index_doc(&context).await,
        RouteId::CreateDoc => document::create_doc(&context).await,
        RouteId::GetDoc => document::get_doc(&context),
        RouteId::DeleteDoc => document::delete_doc(&context).await,
        RouteId::UpdateDoc => document::update_doc(&context).await,
        RouteId::Mget => document::mget(&context),
        RouteId::Bulk => document::bulk(&context).await,
        RouteId::Search => search::search(&mut context).await,
        RouteId::SearchScroll => search::search_scroll(&context).await,
        RouteId::PitOpen => search::pit_open(&context).await,
        RouteId::PitClose => search::pit_close(&context).await,
        RouteId::Count => search::count(&context).await,
        RouteId::ValidateQuery => search::validate_query(&context).await,
        RouteId::SearchShards => search::search_shards(&context).await,
        RouteId::CacheClear => document::cache_clear(&context).await,
        RouteId::Msearch => search::msearch(&context).await,
        RouteId::FieldCaps => search::field_caps(&context).await,
        RouteId::Refresh => document::refresh(&context).await,
        RouteId::RefreshAll => document::refresh_all(&context).await,
        RouteId::Flush => document::flush(&context).await,
        RouteId::FlushAll => document::flush_all(&context).await,
        RouteId::DeleteByQuery => document::delete_by_query(&context).await,
        RouteId::UpdateByQuery => document::update_by_query(&context).await,
        RouteId::Analyze => analyze::analyze(&context),
        RouteId::Aliases => index_admin::aliases(&context),
        RouteId::AliasGet => index_admin::alias_get(&context),
        RouteId::AliasPut => index_admin::alias_put(&context),
        RouteId::AliasDelete => index_admin::alias_delete(&context),
        RouteId::SettingsGet => index_admin::settings_get(&context),
        RouteId::SettingsPut => index_admin::settings_put(&context).await,
        RouteId::OpenIndex => index_admin::open(&context).await,
        RouteId::CloseIndex => index_admin::close(&context),
        RouteId::ForceMerge => index_admin::forcemerge(&context).await,
        RouteId::Stats => index_admin::stats(&context),
        RouteId::Segments => index_admin::segments(&context),
        RouteId::Recovery => index_admin::recovery(&context),
        RouteId::ResolveIndex => index_admin::resolve_index(&context),
        RouteId::IndexTemplatePut => template::put_index_template(&context),
        RouteId::IndexTemplateGet => template::get_index_template(&context),
        RouteId::IndexTemplateDelete => template::delete_index_template(&context),
        RouteId::IndexTemplateSimulate => template::simulate(&context),
        RouteId::IndexTemplateSimulateIndex => template::simulate_index(&context),
        RouteId::ComponentTemplatePut => template::put_component_template(&context),
        RouteId::ComponentTemplateGet => template::get_component_template(&context),
        RouteId::ComponentTemplateDelete => template::delete_component_template(&context),
        RouteId::SnapshotRepositories => snapshot::get_all_repositories(&context),
        RouteId::SnapshotRepositoryPut => snapshot::put_repository(&context).await,
        RouteId::SnapshotRepositoryVerify => snapshot::verify_repository(&context).await,
        RouteId::SnapshotRepositoryGet => snapshot::get_repository(&context),
        RouteId::SnapshotRepositoryDelete => snapshot::delete_repository(&context),
        RouteId::SnapshotCreate => snapshot::create(&context).await,
        RouteId::SnapshotGet => snapshot::get(&context),
        RouteId::SnapshotAll => snapshot::get_all(&context),
        RouteId::SnapshotDelete => snapshot::delete(&context),
        RouteId::SnapshotRestore => snapshot::restore(&context).await,
        RouteId::DataStreamCreate => lifecycle::create_data_stream(&context).await,
        RouteId::DataStreamGet => lifecycle::get_data_stream(&context),
        RouteId::DataStreamDelete => lifecycle::delete_data_stream(&context),
        RouteId::DataStreamRollover => lifecycle::data_stream_rollover(&context).await,
        RouteId::DataStreamStats => lifecycle::data_stream_stats(&context),
        RouteId::Rollover => lifecycle::rollover(&context).await,
        RouteId::IsmPolicyPut => lifecycle::put_ism_policy(&context),
        RouteId::IsmPolicyGet => lifecycle::get_ism_policy(&context),
        RouteId::IsmPolicyDelete => lifecycle::delete_ism_policy(&context),
        RouteId::IsmAdd => lifecycle::attach_ism_policy(&context),
        RouteId::IsmRemove => lifecycle::remove_ism_policy(&context),
        RouteId::IsmExplain => lifecycle::ism_explain(&context),
        RouteId::IsmRetry => lifecycle::ism_retry(&context).await,
        RouteId::IlmPolicyPut => lifecycle::put_ilm_policy(&context),
        RouteId::IlmPolicyGet => lifecycle::get_ilm_policy(&context),
        RouteId::IlmPolicyDelete => lifecycle::delete_ilm_policy(&context),
        RouteId::IlmExplain => lifecycle::ilm_explain(&context),
        RouteId::IlmStatus => lifecycle::ilm_status(&context),
        RouteId::IlmStart => lifecycle::ilm_start(&context),
        RouteId::IlmStop => lifecycle::ilm_stop(&context),
        RouteId::IngestPipelineList => ingest::list(&context),
        RouteId::IngestPipelineGet => ingest::get(&context),
        RouteId::IngestPipelinePut => ingest::put(&context),
        RouteId::IngestPipelineDelete => ingest::delete(&context),
        RouteId::IngestSimulate => ingest::simulate(&context),
        RouteId::NodesIngest => ingest::nodes_ingest(&context),
        RouteId::ScriptPut => script::put(&context),
        RouteId::ScriptGet => script::get(&context),
        RouteId::ScriptDelete => script::delete(&context),
        RouteId::ScriptExecute => script::execute_refused(&context),
        RouteId::Sql => sql::sql(&context).await,
        RouteId::SqlExplain => sql::sql_explain(&context),
        RouteId::SqlClose => sql::sql_close(&context),
        RouteId::Ppl => sql::ppl(&context).await,
        RouteId::PplExplain => sql::ppl_explain(&context),
        RouteId::Reindex => reindex(&context).await,
        RouteId::SearchPipelineList => pipeline::search_pipeline_list(&context),
        RouteId::SearchPipelineGet => pipeline::search_pipeline_get(&context),
        RouteId::SearchPipelinePut => pipeline::search_pipeline_put(&context),
        RouteId::SearchPipelineDelete => pipeline::search_pipeline_delete(&context),
        RouteId::TransformList => pipeline::transform_list(&context),
        RouteId::TransformGet => pipeline::transform_get(&context),
        RouteId::TransformPut => pipeline::transform_put(&context).await,
        RouteId::TransformDelete => pipeline::transform_delete(&context),
        RouteId::TransformStart => pipeline::transform_start(&context),
        RouteId::TransformStop => pipeline::transform_stop(&context),
        RouteId::TransformExplain => pipeline::transform_explain(&context),
        RouteId::TransformStats => pipeline::transform_stats(&context),
        RouteId::TransformStatsAll => pipeline::transform_stats_all(&context),
        RouteId::RemoteInfo => pipeline::remote_info(&context),
        RouteId::Clusters => pipeline::clusters(&context),
    }
}

/// `POST /_reindex` (`T168`; `FR-OS-1106`).
///
/// The engine copies documents through the same search executor and the same
/// raw write, so `dest.pipeline` (or `?pipeline=`) runs exactly as it does for
/// a direct index write. The route forwards the body unchanged and only lifts
/// the two request-level parameters the engine's body does not carry.
async fn reindex(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["pipeline", "refresh", "wait_for_completion"])?;
    if let Some(raw) = context.query.get("wait_for_completion") {
        if raw != "true" {
            return Err(HttpError::unsupported_operation(
                "asynchronous _reindex [wait_for_completion=false] is not implemented in this \
                 build; the copy completes before the response",
            ));
        }
    }
    let mut body = context.json_body(true)?;
    let object = body.as_object_mut().ok_or_else(|| {
        HttpError::parsing("the _reindex body must be a JSON object")
    })?;
    let dest = object
        .entry("dest")
        .or_insert_with(|| Value::Object(serde_json::Map::new()))
        .as_object_mut()
        .ok_or_else(|| HttpError::parsing("_reindex [dest] must be an object"))?;
    if let Some(pipeline) = context.query.get("pipeline") {
        if pipeline.is_empty() {
            return Err(HttpError::bad_request("[pipeline] is empty"));
        }
        dest.insert("pipeline".into(), Value::String(pipeline.to_string()));
    }
    if let Some(raw) = context.query.get("refresh") {
        match raw {
            "true" | "" => {
                object.insert("refresh".into(), Value::Bool(true));
            }
            "false" => {}
            other => {
                return Err(HttpError::bad_request(format!(
                    "parameter [refresh] accepts true|false, got [{other}]"
                )))
            }
        }
    }
    let response = context.engine.reindex(&body).await.map_err(HttpError::from)?;
    Ok(RouteReply::json(200, response))
}

impl RouteContext<'_> {    /// The path `{index}` capture.
    pub fn index(&self) -> Result<&str, HttpError> {
        self.params
            .get("index")
            .map(String::as_str)
            .ok_or_else(|| HttpError::bad_request("the route has no {index} capture"))
    }

    /// The path `{id}` capture.
    pub fn id(&self) -> Result<&str, HttpError> {
        self.params
            .get("id")
            .map(String::as_str)
            .ok_or_else(|| HttpError::bad_request("the route has no {id} capture"))
    }

    /// The path `{field}` capture.
    pub fn field(&self) -> Result<&str, HttpError> {
        self.params
            .get("field")
            .map(String::as_str)
            .ok_or_else(|| HttpError::bad_request("the route has no {field} capture"))
    }

    /// Parse the request body as JSON. `required` makes an empty body a `400`.
    pub fn json_body(&self, required: bool) -> Result<Value, HttpError> {
        if self.body.is_empty() {
            return if required {
                Err(HttpError::parsing("a request body is required"))
            } else {
                Ok(Value::Null)
            };
        }
        serde_json::from_slice(self.body).map_err(|error| {
            HttpError::parsing(format!("request body is not valid JSON: {error}"))
        })
    }

    /// Refuse any parameter this route does not honour (`contracts/…` §1.6).
    pub fn ensure_known(&self, allowed: &[&str]) -> Result<(), HttpError> {
        self.query.ensure_known(allowed)
    }

    /// Resolve the write parameters shared by index/create/update/delete.
    pub fn write_params(&self) -> Result<WriteParams, HttpError> {
        self.write_params_with(&[])
    }

    /// Resolve write parameters plus route-specific extras (for example
    /// `retry_on_conflict` on `_update`), so an unknown parameter is still
    /// refused instead of silently ignored.
    pub fn write_params_with(&self, extra: &[&str]) -> Result<WriteParams, HttpError> {
        let mut allowed = vec![
            "refresh",
            "routing",
            "version",
            "version_type",
            "if_seq_no",
            "if_primary_term",
            "op_type",
            "wait_for_active_shards",
            "pipeline",
        ];
        allowed.extend_from_slice(extra);
        self.ensure_known(&allowed)?;
        let mut params = WriteParams::default();
        if let Some(raw) = self.query.get("pipeline") {
            params.pipeline = Some(raw.to_string());
        }
        if let Some(raw) = self.query.get("refresh") {
            params.refresh = RefreshPolicy::parse(raw).map_err(bad_argument)?;
        }
        params.routing = self.query.get("routing").map(str::to_string);
        params.version = self.query.u64_param("version")?;
        if let Some(raw) = self.query.get("version_type") {
            params.version_type = Some(VersionType::parse(raw).map_err(bad_argument)?);
        }
        params.if_seq_no = self.query.u64_param("if_seq_no")?;
        params.if_primary_term = self.query.u64_param("if_primary_term")?;
        if let Some(raw) = self.query.get("op_type") {
            params.op_type = OpType::parse(raw).map_err(bad_argument)?;
        }
        params.wait_for_active_shards = self.query.get("wait_for_active_shards").map(str::to_string);
        if let Some(raw) = self.query.get("retry_on_conflict") {
            params.retry_on_conflict = raw.parse::<u32>().map_err(|_| {
                HttpError::bad_request(format!(
                    "parameter [retry_on_conflict] accepts a non-negative integer, got [{raw}]"
                ))
            })?;
        }
        Ok(params)
    }

    /// `?refresh` for `_bulk` and `_by_query`.
    pub fn refresh_policy(&self) -> Result<RefreshPolicy, HttpError> {
        match self.query.get("refresh") {
            Some(raw) => RefreshPolicy::parse(raw).map_err(bad_argument),
            None => Ok(RefreshPolicy::False),
        }
    }
}

/// Map an engine parameter refusal onto the documented `400`.
pub(crate) fn bad_argument(error: spacestorage_search::SearchError) -> HttpError {
    HttpError::from(error)
}

/// Render a `serde_json::Value` cell as `_cat` text.
pub(crate) fn cat_cell(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}
