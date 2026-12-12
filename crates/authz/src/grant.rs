//! Per-request effective grant from live role binding (027).

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::permission::Verb;
use crate::principal::PrincipalId;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindingView {
    pub role_name: String,
    pub namespace_id: Option<Uuid>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EffectiveGrant {
    pub principal_id: PrincipalId,
    pub login: String,
    pub cluster_admin: bool,
    pub namespace_id: Option<Uuid>,
    pub namespace_name: Option<String>,
    pub verbs: u16,
    pub generation: u64,
}

impl EffectiveGrant {
    pub fn verb_set(&self) -> Verb {
        Verb::from_bits(self.verbs)
    }

    pub fn has_verb(&self, verb: Verb) -> bool {
        self.verb_set().contains(verb)
    }

    pub fn namespace_scoped(&self) -> bool {
        !self.cluster_admin && self.namespace_id.is_some()
    }
}

/// Inputs loaded by the admin handler; no I/O inside this function.
#[derive(Debug, Clone)]
pub struct GrantInputs {
    pub principal_id: PrincipalId,
    pub login: String,
    pub generation: u64,
    pub admin_token: bool,
    pub session_cluster_admin: bool,
    pub principal_enabled: bool,
    pub binding: Option<BindingView>,
    pub role_verbs: Option<u16>,
    pub namespace_name: Option<String>,
}

pub fn compute_effective_grant(inputs: GrantInputs) -> Option<EffectiveGrant> {
    if inputs.admin_token {
        return Some(EffectiveGrant {
            principal_id: inputs.principal_id,
            login: inputs.login,
            cluster_admin: true,
            namespace_id: None,
            namespace_name: None,
            verbs: Verb::ALL.bits(),
            generation: inputs.generation,
        });
    }
    if !inputs.principal_enabled {
        return None;
    }
    if inputs.session_cluster_admin {
        return Some(EffectiveGrant {
            principal_id: inputs.principal_id,
            login: inputs.login,
            cluster_admin: true,
            namespace_id: None,
            namespace_name: None,
            verbs: Verb::ALL.bits(),
            generation: inputs.generation,
        });
    }
    let Some(binding) = inputs.binding else {
        return Some(EffectiveGrant {
            principal_id: inputs.principal_id,
            login: inputs.login,
            cluster_admin: false,
            namespace_id: None,
            namespace_name: None,
            verbs: 0,
            generation: inputs.generation,
        });
    };
    if binding.namespace_id.is_none() {
        return Some(EffectiveGrant {
            principal_id: inputs.principal_id,
            login: inputs.login,
            cluster_admin: false,
            namespace_id: None,
            namespace_name: None,
            verbs: 0,
            generation: inputs.generation,
        });
    }
    let verbs = resolve_binding_verbs(&binding, inputs.role_verbs);
    if binding.role_name == "replication" {
        return None;
    }
    let cluster_admin = Verb::from_bits(verbs).contains(Verb::CLUSTER_ADMIN);
    Some(EffectiveGrant {
        principal_id: inputs.principal_id,
        login: inputs.login,
        cluster_admin,
        namespace_id: binding.namespace_id,
        namespace_name: inputs.namespace_name,
        verbs: if cluster_admin {
            Verb::ALL.bits()
        } else {
            verbs
        },
        generation: inputs.generation,
    })
}

fn resolve_binding_verbs(binding: &BindingView, role_verbs: Option<u16>) -> u16 {
    if binding.role_name == "admin" {
        return Verb::CLUSTER_ADMIN.bits();
    }
    if let Some(bits) = role_verbs {
        return bits;
    }
    crate::first_binary_implicit_tenant_verbs().bits()
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn inputs(binding: Option<BindingView>) -> GrantInputs {
        GrantInputs {
            principal_id: Uuid::new_v4(),
            login: "ns".into(),
            generation: 1,
            admin_token: false,
            session_cluster_admin: false,
            principal_enabled: true,
            binding,
            role_verbs: None,
            namespace_name: Some("acme".into()),
        }
    }

    #[test]
    fn implicit_tenant_without_stored_role() {
        let binding = BindingView {
            role_name: "tenant".into(),
            namespace_id: Some(Uuid::new_v4()),
        };
        let grant = compute_effective_grant(inputs(Some(binding))).unwrap();
        assert!(grant.has_verb(Verb::READ));
        assert!(grant.has_verb(Verb::WRITE));
        assert!(!grant.has_verb(Verb::METRICS_READ));
        assert!(!grant.has_verb(Verb::AUDIT_READ));
    }

    #[test]
    fn metrics_and_audit_from_role() {
        let binding = BindingView {
            role_name: "metrics-only".into(),
            namespace_id: Some(Uuid::new_v4()),
        };
        let mut g = inputs(Some(binding));
        g.role_verbs = Some(Verb::METRICS_READ.bits());
        let grant = compute_effective_grant(g).unwrap();
        assert!(grant.has_verb(Verb::METRICS_READ));
        assert!(!grant.has_verb(Verb::READ));
    }
}
