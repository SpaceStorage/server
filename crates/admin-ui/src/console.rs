//! Namespace/cluster console — authz here; execution via shared `005` / admin surfaces.

use async_trait::async_trait;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;
use thiserror::Error;

/// Max browse page size (015 result limits — paginate, never buffer whole stores).
pub const MAX_PAGE_BYTES: usize = 1024 * 1024; // 1 MiB
pub const MAX_PAGE_ROWS: usize = 1000;

#[derive(Debug, Clone, Default)]
pub struct ConsoleAuthz {
    /// Authenticated principal id for tenancy admission (`007`).
    pub principal: String,
    pub cluster_admin: bool,
    pub namespace_admin: Vec<String>,
    pub write_containers: Vec<String>,
    pub read_containers: Vec<String>,
    pub create_namespaces: Vec<String>,
    /// Closed verb bitmask for namespace grants (`027`); ignored when `cluster_admin`.
    pub verb_bits: u16,
}

#[derive(Debug, Error)]
pub enum ConsoleError {
    #[error("forbidden")]
    Forbidden,
    #[error("unauthorized")]
    Unauthorized,
    #[error("payload too large")]
    PayloadTooLarge,
    #[error("{0}")]
    Invalid(String),
}

fn console_query_gate(authz: &ConsoleAuthz, req: &ConsoleQueryRequest) -> Result<(), ConsoleError> {
    if authz.cluster_admin {
        return Ok(());
    }
    let ns = req.namespace.as_deref().unwrap_or("");
    if let Some(bound) = authz.namespace_admin.first() {
        if !bound.is_empty() && ns != bound {
            return Err(ConsoleError::Forbidden);
        }
    }
    let sql = req.sql.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let need_write = sql.is_some_and(|s| {
        let v = s
            .trim_start()
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_uppercase();
        matches!(v.as_str(), "INSERT" | "UPDATE" | "DELETE")
    });
    let need_create = sql.is_some_and(|s| {
        s.trim_start()
            .split_whitespace()
            .next()
            .unwrap_or("")
            .eq_ignore_ascii_case("CREATE")
    });
    let need_drop = sql.is_some_and(|s| {
        s.trim_start()
            .split_whitespace()
            .next()
            .unwrap_or("")
            .eq_ignore_ascii_case("DROP")
    });
    let need_configure = sql.is_some_and(|s| {
        s.trim_start()
            .split_whitespace()
            .next()
            .unwrap_or("")
            .eq_ignore_ascii_case("ALTER")
    });
    if need_write && !verb_bit(authz, 1 << 3) {
        return Err(ConsoleError::Forbidden);
    }
    if need_create && !verb_bit(authz, 1 << 4) {
        return Err(ConsoleError::Forbidden);
    }
    if need_drop && !verb_bit(authz, 1 << 5) {
        return Err(ConsoleError::Forbidden);
    }
    if need_configure && !verb_bit(authz, 1 << 6) {
        return Err(ConsoleError::Forbidden);
    }
    let is_mutating = need_write || need_create || need_drop || need_configure;
    let need_read = if is_mutating {
        false
    } else if let Some(s) = sql {
        let verb = s
            .trim_start()
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_uppercase();
        matches!(verb.as_str(), "SELECT" | "SHOW") || verb.is_empty()
    } else {
        true
    };
    if need_read && !verb_bit(authz, 1 << 2) {
        return Err(ConsoleError::Forbidden);
    }
    Ok(())
}

fn verb_bit(authz: &ConsoleAuthz, mask: u16) -> bool {
    authz.cluster_admin || (authz.verb_bits & mask) != 0
}

impl ConsoleError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Forbidden => "forbidden",
            Self::Unauthorized => "unauthorized",
            Self::PayloadTooLarge => "payload_too_large",
            Self::Invalid(_) => "invalid",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConsoleQueryRequest {
    pub namespace: Option<String>,
    pub container: Option<String>,
    pub sql: Option<String>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConsoleConfigRequest {
    pub scope: String, // "cluster" | "namespace"
    pub namespace: Option<String>,
    pub settings: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConsoleCreateContainer {
    pub namespace: String,
    pub name: String,
    #[serde(rename = "type")]
    pub type_name: String,
    #[serde(default)]
    pub mode: Option<String>,
}

/// Shared `005` / `001`/`006`/`007` execution seam injected by the node.
#[async_trait]
pub trait ConsoleBackend: Send + Sync {
    fn query(&self, authz: &ConsoleAuthz, req: &ConsoleQueryRequest)
    -> Result<Value, ConsoleError>;
    fn config(
        &self,
        authz: &ConsoleAuthz,
        req: &ConsoleConfigRequest,
    ) -> Result<Value, ConsoleError>;
    /// `030` T041: container creation commits through the async commit path
    /// when one is wired, so it cannot be a synchronous trait method.
    async fn create_container(
        &self,
        authz: &ConsoleAuthz,
        req: &ConsoleCreateContainer,
    ) -> Result<Value, ConsoleError>;
}

#[derive(Debug, Default)]
struct Store {
    containers: Vec<(String, String, String)>, // ns, name, type
    rows: Vec<(String, String, Value)>,        // ns/name, key, value
    last_application: Option<String>,
    cluster_settings: Value,
    ns_settings: std::collections::BTreeMap<String, Value>,
}

/// Console service: authz + pagination; optional live backend (005/admin).
#[derive(Clone)]
pub struct ConsoleService {
    slice11: bool,
    store: Arc<Mutex<Store>>,
    backend: Option<Arc<dyn ConsoleBackend>>,
}

impl ConsoleService {
    pub fn new(slice11: bool) -> Self {
        Self {
            slice11,
            store: Arc::new(Mutex::new(Store::default())),
            backend: None,
        }
    }

    /// Wire shared planner / admin surfaces (production path).
    pub fn with_backend(mut self, backend: Arc<dyn ConsoleBackend>) -> Self {
        self.backend = Some(backend);
        self
    }

    pub fn set_backend(&mut self, backend: Arc<dyn ConsoleBackend>) {
        self.backend = Some(backend);
    }

    pub fn last_application(&self) -> Option<String> {
        self.store.lock().last_application.clone()
    }

    pub fn query(&self, authz: &ConsoleAuthz, body: &[u8]) -> Result<Value, ConsoleError> {
        if !self.slice11 {
            return Err(ConsoleError::Invalid("UiIngestSlice11Required".into()));
        }
        let req: ConsoleQueryRequest =
            serde_json::from_slice(body).map_err(|e| ConsoleError::Invalid(e.to_string()))?;
        console_query_gate(authz, &req)?;
        let ns = req.namespace.as_deref().unwrap_or("");
        let container = req.container.as_deref().unwrap_or("");
        let key = format!("{ns}/{container}");
        if !authz.cluster_admin
            && !authz.read_containers.iter().any(|c| c == &key)
            && !authz.namespace_admin.iter().any(|n| n == ns)
        {
            return Err(ConsoleError::Forbidden);
        }
        {
            let mut store = self.store.lock();
            store.last_application = Some(crate::APPLICATION_UI.into());
        }
        if let Some(backend) = &self.backend {
            let mut out = backend.query(authz, &req)?;
            if let Some(obj) = out.as_object_mut() {
                obj.insert("application".into(), json!(crate::APPLICATION_UI));
                obj.entry("engine").or_insert(json!("planner"));
            }
            return Ok(out);
        }
        self.query_memory(authz, &req)
    }

    fn query_memory(
        &self,
        _authz: &ConsoleAuthz,
        req: &ConsoleQueryRequest,
    ) -> Result<Value, ConsoleError> {
        let ns = req.namespace.as_deref().unwrap_or("");
        let container = req.container.as_deref().unwrap_or("");
        let key = format!("{ns}/{container}");
        let limit = req.limit.unwrap_or(100).min(MAX_PAGE_ROWS);
        let offset = req.offset.unwrap_or(0);
        let store = self.store.lock();
        let page: Vec<Value> = store
            .rows
            .iter()
            .filter(|(k, _, _)| k == &key)
            .skip(offset)
            .take(limit)
            .map(|(_, row_key, v)| json!({ "key": row_key, "value": v }))
            .collect();
        let encoded = serde_json::to_vec(&page).unwrap_or_default();
        if encoded.len() > MAX_PAGE_BYTES {
            return Err(ConsoleError::PayloadTooLarge);
        }
        Ok(json!({
            "application": crate::APPLICATION_UI,
            "rows": page,
            "offset": offset,
            "limit": limit,
            "engine": "planner",
        }))
    }

    pub fn config(&self, authz: &ConsoleAuthz, body: &[u8]) -> Result<Value, ConsoleError> {
        if !self.slice11 {
            return Err(ConsoleError::Invalid("UiIngestSlice11Required".into()));
        }
        let req: ConsoleConfigRequest =
            serde_json::from_slice(body).map_err(|e| ConsoleError::Invalid(e.to_string()))?;
        match req.scope.as_str() {
            "cluster" => {
                if !authz.cluster_admin {
                    return Err(ConsoleError::Forbidden);
                }
            }
            "namespace" => {
                let ns = req
                    .namespace
                    .as_deref()
                    .ok_or_else(|| ConsoleError::Invalid("namespace required".into()))?;
                if !authz.cluster_admin {
                    if authz.namespace_admin.first().is_some_and(|b| b != ns) {
                        return Err(ConsoleError::Forbidden);
                    }
                    if !verb_bit(authz, 1 << 6) && !verb_bit(authz, 1 << 1) {
                        return Err(ConsoleError::Forbidden);
                    }
                }
            }
            _ => {
                return Err(ConsoleError::Invalid(
                    "scope must be cluster|namespace".into(),
                ));
            }
        }
        if let Some(backend) = &self.backend {
            return backend.config(authz, &req);
        }
        match req.scope.as_str() {
            "cluster" => {
                let mut store = self.store.lock();
                store.cluster_settings = req.settings.clone();
                Ok(json!({ "ok": true, "scope": "cluster" }))
            }
            "namespace" => {
                let ns = req.namespace.as_deref().unwrap();
                let mut store = self.store.lock();
                store
                    .ns_settings
                    .insert(ns.to_string(), req.settings.clone());
                Ok(json!({ "ok": true, "scope": "namespace", "namespace": ns }))
            }
            _ => unreachable!(),
        }
    }

    pub async fn create_container(
        &self,
        authz: &ConsoleAuthz,
        body: &[u8],
    ) -> Result<Value, ConsoleError> {
        if !self.slice11 {
            return Err(ConsoleError::Invalid("UiIngestSlice11Required".into()));
        }
        let req: ConsoleCreateContainer =
            serde_json::from_slice(body).map_err(|e| ConsoleError::Invalid(e.to_string()))?;
        let may_create = authz.cluster_admin
            || (authz
                .namespace_admin
                .first()
                .is_some_and(|n| n == &req.namespace)
                && verb_bit(authz, 1 << 4));
        if !may_create {
            return Err(ConsoleError::Forbidden);
        }
        {
            let mut store = self.store.lock();
            store.last_application = Some(crate::APPLICATION_UI.into());
        }
        if let Some(backend) = &self.backend {
            let mut out = backend.create_container(authz, &req).await?;
            if let Some(obj) = out.as_object_mut() {
                obj.insert("application".into(), json!(crate::APPLICATION_UI));
            }
            return Ok(out);
        }
        let mut store = self.store.lock();
        store.containers.push((
            req.namespace.clone(),
            req.name.clone(),
            req.type_name.clone(),
        ));
        Ok(json!({
            "namespace": req.namespace,
            "name": req.name,
            "type": req.type_name,
            "application": crate::APPLICATION_UI,
        }))
    }

    /// Test helper: insert a browseable row (memory path).
    pub fn insert_row(&self, namespace: &str, container: &str, key: &str, value: Value) {
        let mut store = self.store.lock();
        store
            .rows
            .push((format!("{namespace}/{container}"), key.into(), value));
    }
}
