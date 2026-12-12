//! UI affordance flags from closed 014 verbs (data-model.md).

use crate::grant::EffectiveGrant;
use crate::session::SessionToken;
use serde::Serialize;

#[derive(Debug, Clone, Serialize, Default)]
pub struct Affordances {
    pub namespace_write: bool,
    pub quota_replace: bool,
    pub config_reload: bool,
    pub cluster_stop: bool,
    pub node_drain: bool,
    pub job_control: bool,
    pub audit_read: bool,
    pub metrics_read: bool,
    pub map: bool,
    pub browse: bool,
}

pub fn affordances_for_grant(grant: &EffectiveGrant) -> Affordances {
    if grant.cluster_admin {
        return Affordances {
            namespace_write: true,
            quota_replace: true,
            config_reload: true,
            cluster_stop: true,
            node_drain: true,
            job_control: true,
            audit_read: true,
            metrics_read: true,
            map: true,
            browse: true,
        };
    }
    let v = grant.verb_set();
    Affordances {
        namespace_write: false,
        quota_replace: false,
        config_reload: false,
        cluster_stop: false,
        node_drain: false,
        job_control: false,
        audit_read: v.contains(crate::permission::Verb::AUDIT_READ),
        metrics_read: v.contains(crate::permission::Verb::METRICS_READ),
        map: false,
        browse: v.contains(crate::permission::Verb::READ),
    }
}

/// Legacy entry: prefer [`affordances_for_grant`] with a live grant.
pub fn affordances_for_session(rec: &SessionToken) -> Affordances {
    if rec.cluster_admin {
        return affordances_for_grant(&EffectiveGrant {
            principal_id: rec.principal_id,
            login: rec.login.clone(),
            cluster_admin: true,
            namespace_id: None,
            namespace_name: None,
            verbs: crate::permission::Verb::ALL.bits(),
            generation: rec.generation,
        });
    }
    Affordances::default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grant::EffectiveGrant;
    use crate::permission::Verb;
    use crate::session::SessionToken;
    use std::time::{Duration, Instant};
    use uuid::Uuid;

    fn ns_grant() -> EffectiveGrant {
        EffectiveGrant {
            principal_id: Uuid::new_v4(),
            login: "ns".into(),
            cluster_admin: false,
            namespace_id: Some(Uuid::new_v4()),
            namespace_name: Some("acme".into()),
            verbs: Verb::IMPLICIT_TENANT.bits(),
            generation: 0,
        }
    }

    #[test]
    fn namespace_grant_has_no_cluster_write_affordances() {
        let aff = affordances_for_grant(&ns_grant());
        assert!(!aff.namespace_write);
        assert!(!aff.quota_replace);
        assert!(!aff.config_reload);
        assert!(!aff.cluster_stop);
        assert!(!aff.node_drain);
        assert!(!aff.job_control);
        assert!(!aff.map);
        assert!(aff.browse);
        assert!(!aff.metrics_read);
        assert!(!aff.audit_read);
    }

    #[test]
    fn namespace_session_legacy_without_grant_has_no_implied_affordances() {
        let rec = SessionToken {
            token_hash: [0; 32],
            principal_id: Uuid::new_v4(),
            generation: 0,
            login: "ns".into(),
            cluster_admin: false,
            csrf_token: "aa".into(),
            namespace_scopes: vec!["acme".into()],
            expires_at: Instant::now() + Duration::from_secs(3600),
        };
        let aff = affordances_for_session(&rec);
        assert!(!aff.map);
        assert!(!aff.browse);
        assert!(!aff.metrics_read);
        assert!(!aff.audit_read);
    }

    #[test]
    fn audit_read_only_when_verb_present() {
        let mut g = ns_grant();
        g.verbs = Verb::AUDIT_READ.bits();
        let aff = affordances_for_grant(&g);
        assert!(aff.audit_read);
        assert!(!aff.browse);
    }
}
