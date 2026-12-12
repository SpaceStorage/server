//! Audit entry shape — never includes key material (014 T014 stub).

use serde::{Deserialize, Serialize};
use std::sync::RwLock;
use uuid::Uuid;

use crate::principal::PrincipalId;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditEntry {
    pub id: Uuid,
    pub principal_id: Option<PrincipalId>,
    pub login_at_event: Option<String>,
    pub action: String,
    pub target: String,
    pub namespace_id: Option<Uuid>,
    /// Opaque HLC stamp bytes until clocks crate lands.
    pub time_hlc: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditListError {
    InvalidCursor,
}

#[derive(Debug, Clone)]
pub struct AuditListParams {
    pub limit: usize,
    pub cursor: Option<String>,
    pub namespace: Option<String>,
    /// When set, only entries with this namespace id are returned (`027`).
    pub namespace_id: Option<Uuid>,
    /// Bound namespace name printed on each row when scoped (`027`).
    pub namespace_display: Option<String>,
}

#[derive(Debug, Default)]
pub struct AuditLog {
    entries: Vec<AuditEntry>,
}

impl AuditLog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn append(&mut self, entry: AuditEntry) {
        self.entries.push(entry);
    }

    pub fn list(
        &self,
        params: &AuditListParams,
    ) -> Result<(Vec<serde_json::Value>, Option<String>), AuditListError> {
        let mut rows: Vec<_> = self
            .entries
            .iter()
            .filter(|e| match params.namespace_id {
                Some(ns) => e.namespace_id == Some(ns),
                None => true,
            })
            .collect();
        rows.sort_by(|a, b| b.id.cmp(&a.id));
        let start =
            if let Some(cursor_id) = params.cursor.as_ref().and_then(|c| Uuid::parse_str(c).ok()) {
                match rows.iter().position(|e| e.id == cursor_id) {
                    Some(i) => i + 1,
                    None => return Err(AuditListError::InvalidCursor),
                }
            } else if params.cursor.is_some() {
                return Err(AuditListError::InvalidCursor);
            } else {
                0
            };
        let slice = rows.into_iter().skip(start).take(params.limit);
        let mut out = Vec::new();
        let mut last_id = None;
        let ns_field = params
            .namespace_display
            .as_ref()
            .map(|n| serde_json::json!(n))
            .unwrap_or(serde_json::Value::Null);
        for e in slice {
            last_id = Some(e.id);
            out.push(serde_json::json!({
                "id": e.id,
                "principal": e.login_at_event.as_deref().unwrap_or(""),
                "action": e.action,
                "target": e.target,
                "time": serde_json::Value::Null,
                "namespace": ns_field.clone(),
            }));
        }
        let next = if out.len() == params.limit {
            last_id.map(|id| id.to_string())
        } else {
            None
        };
        Ok((out, next))
    }
}

#[derive(Debug, Default)]
pub struct SharedAuditLog(RwLock<AuditLog>);

impl SharedAuditLog {
    pub fn new() -> Self {
        Self(RwLock::new(AuditLog::new()))
    }

    pub fn append(&self, entry: AuditEntry) {
        if let Ok(mut g) = self.0.write() {
            g.append(entry);
        }
    }

    pub fn list(
        &self,
        params: AuditListParams,
    ) -> Result<(Vec<serde_json::Value>, Option<String>), AuditListError> {
        match self.0.read() {
            Ok(g) => g.list(&params),
            Err(_) => Ok((Vec::new(), None)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn entry(id: Uuid, ns: Option<Uuid>) -> AuditEntry {
        AuditEntry {
            id,
            principal_id: None,
            login_at_event: Some("op".into()),
            action: "test".into(),
            target: "t".into(),
            namespace_id: ns,
            time_hlc: vec![],
        }
    }

    #[test]
    fn namespace_filter_and_invalid_cursor() {
        let acme = Uuid::new_v4();
        let beta = Uuid::new_v4();
        let e_acme = Uuid::new_v4();
        let e_beta = Uuid::new_v4();
        let mut log = AuditLog::new();
        log.append(entry(e_acme, Some(acme)));
        log.append(entry(e_beta, Some(beta)));
        let params = AuditListParams {
            limit: 10,
            cursor: Some(e_beta.to_string()),
            namespace: None,
            namespace_id: Some(acme),
            namespace_display: Some("acme".into()),
        };
        assert_eq!(log.list(&params), Err(AuditListError::InvalidCursor));
        let params = AuditListParams {
            limit: 10,
            cursor: Some(e_acme.to_string()),
            namespace: None,
            namespace_id: Some(acme),
            namespace_display: Some("acme".into()),
        };
        let (rows, _) = log.list(&params).unwrap();
        assert!(rows.is_empty());
        assert_eq!(rows.len(), 0);
    }
}
