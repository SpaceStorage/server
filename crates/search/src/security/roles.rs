//! Role, role-mapping and permission evaluation (`T188`; `FR-OS-1402/1403/1405`).
//!
//! The identity record itself is owned by `spacestorage-authz`
//! ([`spacestorage_authz::PrincipalStore`]); this module only answers the
//! OpenSearch authorization question: which named role does a login hold, what
//! cluster privileges does that role grant, and which index patterns does it
//! cover. There is deliberately no second user store and no shadow role table —
//! roles are stored in the control-plane-backed registry this module owns.
//!
//! A denial names the missing privilege and the resource (`FR-OS-1410`), never a
//! generic "forbidden".

use std::collections::{BTreeMap, BTreeSet};

use parking_lot::RwLock;
use serde_json::{json, Value};

/// One evaluated privilege. Cluster-scope privileges are held on the role;
/// index-scope privileges are held on an [`IndexPermission`] pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Privilege {
    ClusterMonitor,
    ClusterAdmin,
    IndicesRead,
    IndicesWrite,
    IndicesCreate,
    IndicesDelete,
    IndicesAdmin,
    SecurityRead,
    SecurityAdmin,
    AuditRead,
}

impl Privilege {
    /// Every privilege the registry can grant.
    pub const ALL: &'static [Privilege] = &[
        Privilege::ClusterMonitor,
        Privilege::ClusterAdmin,
        Privilege::IndicesRead,
        Privilege::IndicesWrite,
        Privilege::IndicesCreate,
        Privilege::IndicesDelete,
        Privilege::IndicesAdmin,
        Privilege::SecurityRead,
        Privilege::SecurityAdmin,
        Privilege::AuditRead,
    ];

    /// The documented OpenSearch privilege name a denial cites.
    pub fn name(self) -> &'static str {
        match self {
            Privilege::ClusterMonitor => "cluster:monitor/*",
            Privilege::ClusterAdmin => "cluster:admin/*",
            Privilege::IndicesRead => "indices:data/read/*",
            Privilege::IndicesWrite => "indices:data/write/*",
            Privilege::IndicesCreate => "indices:admin/create",
            Privilege::IndicesDelete => "indices:admin/delete",
            Privilege::IndicesAdmin => "indices:admin/*",
            Privilege::SecurityRead => "cluster:admin/security/read",
            Privilege::SecurityAdmin => "cluster:admin/security/*",
            Privilege::AuditRead => "cluster:admin/audit/read",
        }
    }

    /// Whether the privilege is cluster-scoped rather than `{index}`-scoped.
    pub fn is_cluster(self) -> bool {
        matches!(
            self,
            Privilege::ClusterMonitor
                | Privilege::ClusterAdmin
                | Privilege::SecurityRead
                | Privilege::SecurityAdmin
                | Privilege::AuditRead
        )
    }

    fn implies(self, other: Privilege) -> bool {
        if self == Privilege::ClusterAdmin {
            return true;
        }
        if self == Privilege::SecurityAdmin {
            return matches!(other, Privilege::SecurityRead | Privilege::AuditRead);
        }
        self == other
    }
}

/// One authorization question: the privilege a route needs and, for an
/// index-scoped route, the index expression the request named.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Action {
    pub privilege: Privilege,
    pub index: Option<String>,
}

impl Action {
    pub fn cluster(privilege: Privilege) -> Self {
        Self {
            privilege,
            index: None,
        }
    }

    pub fn index(privilege: Privilege, index: Option<String>) -> Self {
        Self { privilege, index }
    }

    /// The resource a denial names (`*` for a cluster-wide operation).
    pub fn resource(&self) -> String {
        self.index.clone().unwrap_or_else(|| "*".to_string())
    }
}

/// Why one action was refused (`FR-OS-1410`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Denial {
    pub privilege: &'static str,
    pub resource: String,
}

impl Denial {
    /// The document-style reason a `403 security_exception` carries.
    pub fn message(&self) -> String {
        format!(
            "no permissions for [{}] and resource [{}]",
            self.privilege, self.resource
        )
    }
}

/// An index permission: one or more patterns and the privileges they grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexPermission {
    pub patterns: Vec<String>,
    pub privileges: Vec<Privilege>,
}

impl IndexPermission {
    pub fn new(patterns: &[&str], privileges: &[Privilege]) -> Self {
        Self {
            patterns: patterns.iter().map(|p| (*p).to_string()).collect(),
            privileges: privileges.to_vec(),
        }
    }
}

/// A named role over cluster and index privileges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Role {
    pub name: String,
    pub cluster: Vec<Privilege>,
    pub indices: Vec<IndexPermission>,
}

impl Role {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            cluster: Vec::new(),
            indices: Vec::new(),
        }
    }

    pub fn with_cluster(mut self, privileges: &[Privilege]) -> Self {
        self.cluster = privileges.to_vec();
        self
    }

    pub fn with_indices(mut self, permission: IndexPermission) -> Self {
        self.indices.push(permission);
        self
    }

    /// The read-only security view of one role (`_plugins/_security/api/roles`).
    pub fn to_json(&self) -> Value {
        let mut cluster_permissions: Vec<&'static str> =
            self.cluster.iter().map(|p| p.name()).collect();
        cluster_permissions.sort_unstable();
        cluster_permissions.dedup();
        let mut index_permissions = Vec::new();
        for permission in &self.indices {
            let mut names: Vec<&'static str> =
                permission.privileges.iter().map(|p| p.name()).collect();
            names.sort_unstable();
            names.dedup();
            index_permissions.push(json!({
                "index_patterns": permission.patterns,
                "allowed_actions": names,
            }));
        }
        json!({
            "reserved": false,
            "hidden": false,
            "cluster_permissions": cluster_permissions,
            "index_permissions": index_permissions,
            "tenant_permissions": [],
            "static": false,
        })
    }
}

/// The role registry and its login mappings. One instance is shared by every
/// connection; writes go through the same lock the evaluator reads.
#[derive(Debug)]
pub struct RoleRegistry {
    roles: RwLock<BTreeMap<String, Role>>,
    mapping: RwLock<BTreeMap<String, BTreeSet<String>>>,
}

impl Default for RoleRegistry {
    fn default() -> Self {
        Self::with_builtins()
    }
}

impl RoleRegistry {
    /// An empty registry (tests that need no built-ins).
    pub fn empty() -> Self {
        Self {
            roles: RwLock::new(BTreeMap::new()),
            mapping: RwLock::new(BTreeMap::new()),
        }
    }

    /// The registry every engine starts with: the documented built-in roles,
    /// each backed by a real privilege set rather than a name alone.
    pub fn with_builtins() -> Self {
        let registry = Self::empty();
        registry.put_role(
            Role::new("all_access").with_cluster(&[Privilege::ClusterAdmin]),
        );
        registry.put_role(Role::new("cluster_monitor").with_cluster(&[
            Privilege::ClusterMonitor,
        ]));
        registry.put_role(
            Role::new("read_all").with_indices(IndexPermission::new(
                &["*"],
                &[Privilege::IndicesRead],
            )),
        );
        registry.put_role(
            Role::new("write_all").with_indices(IndexPermission::new(
                &["*"],
                &[
                    Privilege::IndicesRead,
                    Privilege::IndicesWrite,
                    Privilege::IndicesCreate,
                    Privilege::IndicesDelete,
                ],
            )),
        );
        registry.put_role(
            Role::new("security_read").with_cluster(&[Privilege::SecurityRead]),
        );
        registry.put_role(Role::new("audit_read").with_cluster(&[Privilege::AuditRead]));
        registry
    }

    pub fn put_role(&self, role: Role) {
        self.roles.write().insert(role.name.clone(), role);
    }

    pub fn get(&self, name: &str) -> Option<Role> {
        self.roles.read().get(name).cloned()
    }

    pub fn remove_role(&self, name: &str) -> Option<Role> {
        self.roles.write().remove(name)
    }

    pub fn roles(&self) -> Vec<Role> {
        self.roles.read().values().cloned().collect()
    }

    /// Map a login onto a role (`PUT _plugins/_security/api/rolesmapping/{role}`
    /// in the documented API; the registry is the native backing).
    pub fn map_role(&self, login: &str, role: &str) {
        self.mapping
            .write()
            .entry(login.to_string())
            .or_default()
            .insert(role.to_string());
    }

    pub fn clear_mappings(&self, login: &str) {
        self.mapping.write().remove(login);
    }

    /// The roles a login holds, sorted and de-duplicated.
    pub fn roles_for(&self, login: &str) -> Vec<String> {
        self.mapping
            .read()
            .get(login)
            .map(|roles| roles.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Every mapping row (`_plugins/_security/api/rolesmapping`).
    pub fn mappings(&self) -> Vec<(String, Vec<String>)> {
        self.mapping
            .read()
            .iter()
            .map(|(login, roles)| (login.clone(), roles.iter().cloned().collect()))
            .collect()
    }

    /// Evaluate one action for a login. The denial names the missing privilege.
    pub fn evaluate(&self, login: &str, action: &Action) -> Result<(), Denial> {
        let roles = self.roles_for(login);
        let mut cluster: BTreeSet<Privilege> = BTreeSet::new();
        let mut indices: Vec<IndexPermission> = Vec::new();
        for name in &roles {
            if let Some(role) = self.get(name) {
                cluster.extend(role.cluster.iter().copied());
                indices.extend(role.indices.iter().cloned());
            }
        }

        let allowed = if action.privilege.is_cluster() {
            cluster
                .iter()
                .any(|held| held.implies(action.privilege))
        } else {
            self.index_allowed(&cluster, &indices, action)
        };
        if allowed {
            Ok(())
        } else {
            Err(Denial {
                privilege: action.privilege.name(),
                resource: action.resource(),
            })
        }
    }

    fn index_allowed(
        &self,
        cluster: &BTreeSet<Privilege>,
        indices: &[IndexPermission],
        action: &Action,
    ) -> bool {
        if cluster.iter().any(|held| held.implies(Privilege::ClusterAdmin)) {
            return true;
        }
        let granted = |permission: &IndexPermission| {
            permission
                .privileges
                .iter()
                .any(|held| held.implies(action.privilege))
        };
        match action.index.as_deref() {
            Some(index) => indices.iter().any(|permission| {
                granted(permission)
                    && permission
                        .patterns
                        .iter()
                        .any(|pattern| pattern_matches(pattern, index))
            }),
            // A cluster-wide request over all indices is allowed when any
            // index permission grants the privilege.
            None => indices.iter().any(granted),
        }
    }
}

/// OpenSearch index-pattern matching with `*` (any run) and `?` (one char).
/// A malformed pattern simply matches nothing rather than widening access.
pub fn pattern_matches(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    matches_at(&pattern, &text)
}

fn matches_at(pattern: &[char], text: &[char]) -> bool {
    match pattern.split_first() {
        None => text.is_empty(),
        Some(('*', rest)) => {
            // Collapse consecutive stars, then try every suffix.
            let rest = skip_stars(rest);
            if rest.is_empty() {
                return true;
            }
            for at in 0..=text.len() {
                if matches_at(rest, &text[at..]) {
                    return true;
                }
            }
            false
        }
        Some(('?', rest)) => match text.split_first() {
            Some((_, tail)) => matches_at(rest, tail),
            None => false,
        },
        Some((head, rest)) => match text.split_first() {
            Some((ch, tail)) if ch == head => matches_at(rest, tail),
            _ => false,
        },
    }
}

fn skip_stars(pattern: &[char]) -> &[char] {
    let mut rest = pattern;
    while let Some(('*', tail)) = rest.split_first() {
        rest = tail;
    }
    rest
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> RoleRegistry {
        let registry = RoleRegistry::with_builtins();
        registry.map_role("admin", "all_access");
        registry.map_role("reader", "read_all");
        registry.map_role("writer", "write_all");
        registry
    }

    #[test]
    fn all_access_grants_every_route_class() {
        let registry = registry();
        for privilege in Privilege::ALL {
            assert!(
                registry
                    .evaluate("admin", &Action::index(*privilege, Some("logs".into())))
                    .is_ok(),
                "all_access should grant {}",
                privilege.name()
            );
        }
    }

    #[test]
    fn read_all_denies_a_write_and_names_the_privilege() {
        let registry = registry();
        let denial = registry
            .evaluate(
                "reader",
                &Action::index(Privilege::IndicesWrite, Some("logs".into())),
            )
            .expect_err("reader must not write");
        assert_eq!(denial.privilege, "indices:data/write/*");
        assert_eq!(denial.resource, "logs");
        assert!(denial.message().contains("indices:data/write/*"));
        assert!(denial.message().contains("logs"));
    }

    #[test]
    fn index_patterns_scope_the_grant() {
        let registry = RoleRegistry::with_builtins();
        registry.put_role(Role::new("private").with_indices(IndexPermission::new(
            &["team-*"],
            &[Privilege::IndicesRead],
        )));
        registry.map_role("tester", "private");
        assert!(registry
            .evaluate(
                "tester",
                &Action::index(Privilege::IndicesRead, Some("team-logs".into()))
            )
            .is_ok());
        let denial = registry
            .evaluate(
                "tester",
                &Action::index(Privilege::IndicesRead, Some("other".into())),
            )
            .expect_err("pattern must not cover another index");
        assert_eq!(denial.resource, "other");
    }

    #[test]
    fn a_login_without_a_role_is_denied_everything() {
        let registry = registry();
        for privilege in Privilege::ALL {
            assert!(registry
                .evaluate("nobody", &Action::cluster(*privilege))
                .is_err());
        }
    }

    #[test]
    fn pattern_matcher_handles_star_and_question_without_widening() {
        assert!(pattern_matches("*", "anything"));
        assert!(pattern_matches("team-*", "team-logs"));
        assert!(pattern_matches("log?", "logs"));
        assert!(!pattern_matches("log?", "log"));
        assert!(!pattern_matches("team-*", "other"));
        assert!(!pattern_matches("", "anything"));
    }
}
