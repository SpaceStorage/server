//! Roles, password authentication and permissions (`system_auth`).
//!
//! Authentication is `PasswordAuthenticator`-shaped: a role with `login = true`
//! and a salted hash can open a session. Authorization is the Cassandra
//! permission model (resource + permission), with superusers bypassing checks.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use spacestorage_authz::{PrincipalRecord, PrincipalStore};
use spacestorage_tenancy::Tenancy;

use crate::ast::{Grant, Resource, Statement};
use crate::error::{CassandraError, Result};
use crate::exec::{ColumnSpec, ExecResult, RowSet};
use crate::engine::EngineSession;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Role {
    pub name: String,
    pub superuser: bool,
    pub login: bool,
    /// `hex(salt):hex(sha256(salt || password))`; `None` means "cannot log in".
    pub salted_hash: Option<String>,
    pub member_of: BTreeSet<String>,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct PermissionEntry {
    pub role: String,
    pub resource: String,
    pub permission: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AuthState {
    pub roles: BTreeMap<String, Role>,
    pub permissions: BTreeSet<PermissionEntry>,
}

/// `031` T099: production credentials come from the projected cluster
/// `PrincipalStore` and their namespace binding from the `Tenancy` registry.
/// No lab role is seeded and `demo`/`demo` has no fallback path.
pub struct ProductionAuth {
    principals: Arc<PrincipalStore>,
    tenancy: Arc<Tenancy>,
}

impl std::fmt::Debug for ProductionAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProductionAuth").finish()
    }
}

impl ProductionAuth {
    pub fn new(principals: Arc<PrincipalStore>, tenancy: Arc<Tenancy>) -> Self {
        Self { principals, tenancy }
    }

    pub fn authenticate(&self, user: &str, password: &str) -> Option<PrincipalRecord> {
        self.principals.authenticate(user, password)
    }

    pub fn principal(&self, login: &str) -> Option<PrincipalRecord> {
        self.principals
            .get(login)
            .filter(|record| record.enabled)
    }

    pub fn principals(&self) -> &PrincipalStore {
        &self.principals
    }

    pub fn namespace_of(&self, login: &str) -> Option<String> {
        let record = self.principal(login)?;
        let id = record.namespace_binding?;
        self.tenancy
            .registry
            .lock()
            .get_by_id(id)
            .map(|ns| ns.name.clone())
    }

    pub fn is_cluster_admin(&self, login: &str) -> bool {
        self.principal(login)
            .map(|record| record.cluster_admin)
            .unwrap_or(false)
    }

    /// Resolve the one namespace a principal may open. Fail closed when a
    /// non-admin principal has no binding or the bound namespace is absent
    /// from the cluster registry.
    pub fn bind_namespace(&self, login: &str, requested: Option<&str>) -> std::result::Result<String, String> {
        let record = self
            .principal(login)
            .ok_or_else(|| "principal is not provisioned".to_string())?;
        let registered = self.tenancy.registry.lock();
        let bound = match record.namespace_binding {
            Some(id) => registered
                .get_by_id(id)
                .map(|ns| ns.name.clone())
                .ok_or_else(|| "unprovisioned namespace".to_string())?,
            None if record.cluster_admin => requested
                .map(str::to_string)
                .ok_or_else(|| "unprovisioned namespace".to_string())?,
            None => return Err("principal has no namespace binding".to_string()),
        };
        if let Some(requested) = requested {
            if !record.cluster_admin && requested != bound {
                return Err(format!(
                    "AccessDenied{{verb=bind, datatype=keyspace, namespace={requested}}}"
                ));
            }
            if registered.get_by_name(requested).is_none() {
                return Err(format!("NamespaceNotFound{{name={requested}}}"));
            }
        }
        Ok(bound)
    }
}

pub struct AuthStore {
    state: RwLock<AuthState>,
    production: Option<Arc<ProductionAuth>>,
}

impl std::fmt::Debug for AuthStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthStore")
            .field("roles", &self.state.read().map(|s| s.roles.len()).unwrap_or(0))
            .field("production", &self.production.is_some())
            .finish()
    }
}

const AUTH_FILE: &str = "auth.json";

impl AuthStore {
    pub fn load(root: &Path) -> Result<Self> {
        Self::load_with(root, None)
    }

    pub fn load_with(root: &Path, production: Option<Arc<ProductionAuth>>) -> Result<Self> {
        let path = root.join(AUTH_FILE);
        let state = if path.exists() {
            let bytes = std::fs::read(&path)
                .map_err(|e| CassandraError::Storage(format!("read {}: {e}", path.display())))?;
            serde_json::from_slice(&bytes).unwrap_or_default()
        } else {
            AuthState::default()
        };
        let production_enabled = production.is_some();
        let store = Self {
            state: RwLock::new(state),
            production,
        };
        // Production never seeds a lab `cassandra`/`cassandra` role.
        if !production_enabled && store.roles().is_empty() {
            store.create_role("cassandra", true, true, Some("cassandra"))?;
            store.persist(root)?;
        }
        Ok(store)
    }

    pub fn production(&self) -> Option<&Arc<ProductionAuth>> {
        self.production.as_ref()
    }

    fn persist(&self, root: &Path) -> Result<()> {
        let state = self.state.read().expect("auth");
        let json = serde_json::to_vec_pretty(&*state)
            .map_err(|e| CassandraError::Storage(format!("serialize auth: {e}")))?;
        drop(state);
        let path = root.join(AUTH_FILE);
        let tmp = path.with_extension("tmp");
        {
            use std::io::Write as _;
            let mut file = std::fs::File::create(&tmp)
                .map_err(|e| CassandraError::Storage(format!("create {}: {e}", tmp.display())))?;
            file.write_all(&json)
                .map_err(|e| CassandraError::Storage(format!("write {}: {e}", tmp.display())))?;
            file.sync_all()
                .map_err(|e| CassandraError::Storage(format!("sync {}: {e}", tmp.display())))?;
        }
        std::fs::rename(&tmp, &path)
            .map_err(|e| CassandraError::Storage(format!("rename {}: {e}", path.display())))?;
        Ok(())
    }

    pub fn roles(&self) -> Vec<Role> {
        self.state
            .read()
            .expect("auth")
            .roles
            .values()
            .cloned()
            .collect()
    }

    pub fn role(&self, name: &str) -> Option<Role> {
        self.state
            .read()
            .expect("auth")
            .roles
            .get(&name.to_ascii_lowercase())
            .cloned()
    }

    pub fn permissions(&self) -> Vec<PermissionEntry> {
        self.state
            .read()
            .expect("auth")
            .permissions
            .iter()
            .cloned()
            .collect()
    }

    pub fn create_role(
        &self,
        name: &str,
        superuser: bool,
        login: bool,
        password: Option<&str>,
    ) -> Result<()> {
        let key = name.to_ascii_lowercase();
        let mut state = self.state.write().expect("auth");
        if state.roles.contains_key(&key) {
            return Err(CassandraError::Invalid(format!(
                "Role '{name}' already exists"
            )));
        }
        state.roles.insert(
            key.clone(),
            Role {
                name: key,
                superuser,
                login,
                salted_hash: password.map(hash_password),
                member_of: BTreeSet::new(),
                created_at_ms: crate::store::now_ms(),
            },
        );
        Ok(())
    }

    /// Hash a password the way `system_auth.roles.salted_hash` stores it.
    pub fn set_password(&self, name: &str, password: &str) -> Result<()> {
        let key = name.to_ascii_lowercase();
        let mut state = self.state.write().expect("auth");
        let role = state
            .roles
            .get_mut(&key)
            .ok_or_else(|| CassandraError::Invalid(format!("Role '{name}' does not exist")))?;
        role.salted_hash = Some(hash_password(password));
        role.login = true;
        Ok(())
    }

    /// Check credentials. Returns the role on success.
    pub fn authenticate(&self, user: &str, password: &str) -> Option<Role> {
        if let Some(production) = &self.production {
            let record = production.authenticate(user, password)?;
            let superuser = record.cluster_admin;
            return Some(Role {
                name: record.login.as_str().to_ascii_lowercase(),
                superuser,
                login: true,
                salted_hash: None,
                member_of: BTreeSet::new(),
                created_at_ms: 0,
            });
        }
        let state = self.state.read().expect("auth");
        let role = state.roles.get(&user.to_ascii_lowercase())?;
        if !role.login {
            return None;
        }
        let hash = role.salted_hash.as_ref()?;
        let (salt, expected) = hash.split_once(':')?;
        let actual = sha256_hex(format!("{salt}{password}").as_bytes());
        if actual == expected {
            Some(role.clone())
        } else {
            None
        }
    }

    /// Whether a role may perform `permission` on `resource`.
    pub fn authorize(&self, user: Option<&str>, permission: &str, resource: &str) -> bool {
        if let Some(production) = &self.production {
            let Some(login) = user else {
                return false;
            };
            return production
                .principal(login)
                .map(|record| record.cluster_admin)
                .unwrap_or(false);
        }
        let Some(user) = user else {
            // No authenticated principal (AllowAllAuthenticator mode).
            return true;
        };
        let state = self.state.read().expect("auth");
        let Some(role) = state.roles.get(&user.to_ascii_lowercase()) else {
            return false;
        };
        if role.superuser {
            return true;
        }
        let mut roles = BTreeSet::new();
        collect_roles(&state, &role.name, &mut roles);
        state.permissions.iter().any(|entry| {
            roles.contains(&entry.role)
                && entry.permission.eq_ignore_ascii_case(permission)
                && resource_matches(&entry.resource, resource)
        })
    }

    pub fn execute(
        &self,
        root: &Path,
        statement: &Statement,
        session: &EngineSession,
    ) -> Result<ExecResult> {
        match statement {
            Statement::CreateRole(create) => {
                if !self.authorize_for(session, "CREATE", "roles") {
                    return Err(CassandraError::Unauthorized(format!(
                        "CREATE ROLE {}",
                        create.name
                    )));
                }
                if self.role(&create.name).is_some() {
                    if create.if_not_exists {
                        return Ok(ExecResult::Void);
                    }
                    return Err(CassandraError::Invalid(format!(
                        "Role '{}' already exists",
                        create.name
                    )));
                }
                self.create_role(
                    &create.name,
                    create.superuser,
                    create.login,
                    create.password.as_deref(),
                )?;
                self.persist(root)?;
                Ok(ExecResult::Void)
            }
            Statement::AlterRole(alter) => {
                if !self.authorize_for(session, "ALTER", "roles") {
                    return Err(CassandraError::Unauthorized(format!(
                        "ALTER ROLE {}",
                        alter.name
                    )));
                }
                let key = alter.name.to_ascii_lowercase();
                {
                    let mut state = self.state.write().expect("auth");
                    let role = state.roles.get_mut(&key).ok_or_else(|| {
                        CassandraError::Invalid(format!("Role '{}' does not exist", alter.name))
                    })?;
                    if let Some(superuser) = alter.superuser {
                        role.superuser = superuser;
                    }
                    if let Some(login) = alter.login {
                        role.login = login;
                    }
                }
                if let Some(password) = &alter.password {
                    self.set_password(&alter.name, password)?;
                }
                self.persist(root)?;
                Ok(ExecResult::Void)
            }
            Statement::DropRole { name, if_exists } => {
                if !self.authorize_for(session, "DROP", "roles") {
                    return Err(CassandraError::Unauthorized(format!("DROP ROLE {name}")));
                }
                let key = name.to_ascii_lowercase();
                let mut state = self.state.write().expect("auth");
                if state.roles.remove(&key).is_none() {
                    if *if_exists {
                        return Ok(ExecResult::Void);
                    }
                    return Err(CassandraError::Invalid(format!(
                        "Role '{name}' does not exist"
                    )));
                }
                state.permissions.retain(|p| p.role != key);
                for role in state.roles.values_mut() {
                    role.member_of.remove(&key);
                }
                drop(state);
                self.persist(root)?;
                Ok(ExecResult::Void)
            }
            Statement::Grant(grant) => {
                if !self.authorize_for(session, "AUTHORIZE", "roles") {
                    return Err(CassandraError::Unauthorized("GRANT".into()));
                }
                self.grant(root, grant, true)?;
                Ok(ExecResult::Void)
            }
            Statement::Revoke(grant) => {
                if !self.authorize_for(session, "AUTHORIZE", "roles") {
                    return Err(CassandraError::Unauthorized("REVOKE".into()));
                }
                self.grant(root, grant, false)?;
                Ok(ExecResult::Void)
            }
            Statement::ListRoles(list) => Ok(ExecResult::Rows(self.list_roles(list.role.as_deref()))),
            Statement::ListPermissions(list) => Ok(ExecResult::Rows(self.list_permissions(
                list.role.as_deref(),
                list.resource.as_ref(),
            ))),
            other => Err(CassandraError::Unsupported(format!(
                "not an auth statement: {other:?}"
            ))),
        }
    }

    fn authorize_for(&self, session: &EngineSession, permission: &str, resource: &str) -> bool {
        self.authorize(session.user.as_deref(), permission, resource)
    }

    fn grant(&self, root: &Path, grant: &Grant, add: bool) -> Result<()> {
        let role = grant.role.to_ascii_lowercase();
        if !self
            .state
            .read()
            .expect("auth")
            .roles
            .contains_key(&role)
        {
            return Err(CassandraError::Invalid(format!(
                "Role '{}' does not exist",
                grant.role
            )));
        }
        if let Resource::Role(target) = &grant.resource {
            let target = target.to_ascii_lowercase();
            let mut state = self.state.write().expect("auth");
            let Some(target_role) = state.roles.get_mut(&target) else {
                return Err(CassandraError::Invalid(format!(
                    "Role '{target}' does not exist"
                )));
            };
            if add {
                target_role.member_of.insert(role);
            } else {
                target_role.member_of.remove(&role);
            }
            drop(state);
            self.persist(root)?;
            return Ok(());
        }
        let entry = PermissionEntry {
            role,
            resource: resource_name(&grant.resource),
            permission: grant.permission.to_ascii_uppercase(),
        };
        {
            let mut state = self.state.write().expect("auth");
            if add {
                state.permissions.insert(entry);
            } else {
                state.permissions.remove(&entry);
            }
        }
        self.persist(root)?;
        Ok(())
    }

    fn list_roles(&self, filter: Option<&str>) -> RowSet {
        let columns = vec![
            ColumnSpec::new("system_auth", "roles", "role", spacestorage_types::CqlType::Text),
            ColumnSpec::new(
                "system_auth",
                "roles",
                "can_login",
                spacestorage_types::CqlType::Boolean,
            ),
            ColumnSpec::new(
                "system_auth",
                "roles",
                "is_superuser",
                spacestorage_types::CqlType::Boolean,
            ),
            ColumnSpec::new(
                "system_auth",
                "roles",
                "member_of",
                spacestorage_types::CqlType::Set(Box::new(spacestorage_types::CqlType::Text)),
            ),
            ColumnSpec::new(
                "system_auth",
                "roles",
                "salted_hash",
                spacestorage_types::CqlType::Text,
            ),
        ];
        let mut set = RowSet::empty(columns);
        for role in self.roles() {
            if let Some(filter) = filter {
                if !role.name.eq_ignore_ascii_case(filter) {
                    continue;
                }
            }
            let member_of = spacestorage_types::CqlValue::Set(
                role.member_of
                    .iter()
                    .map(|m| spacestorage_types::CqlValue::Text(m.clone()))
                    .collect(),
            );
            set.rows.push(vec![
                encode(&spacestorage_types::CqlType::Text, spacestorage_types::CqlValue::Text(role.name.clone())),
                encode(
                    &spacestorage_types::CqlType::Boolean,
                    spacestorage_types::CqlValue::Boolean(role.login),
                ),
                encode(
                    &spacestorage_types::CqlType::Boolean,
                    spacestorage_types::CqlValue::Boolean(role.superuser),
                ),
                encode(
                    &spacestorage_types::CqlType::Set(Box::new(spacestorage_types::CqlType::Text)),
                    member_of,
                ),
                role.salted_hash
                    .clone()
                    .map(|h| h.into_bytes()),
            ]);
        }
        set
    }

    fn list_permissions(&self, role: Option<&str>, resource: Option<&Resource>) -> RowSet {
        let columns = vec![
            ColumnSpec::new(
                "system_auth",
                "role_permissions",
                "role",
                spacestorage_types::CqlType::Text,
            ),
            ColumnSpec::new(
                "system_auth",
                "role_permissions",
                "resource",
                spacestorage_types::CqlType::Text,
            ),
            ColumnSpec::new(
                "system_auth",
                "role_permissions",
                "permissions",
                spacestorage_types::CqlType::Set(Box::new(spacestorage_types::CqlType::Text)),
            ),
        ];
        let wanted = resource.map(resource_name);
        let mut grouped: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
        for entry in self.permissions() {
            if let Some(role) = role {
                if !entry.role.eq_ignore_ascii_case(role) {
                    continue;
                }
            }
            if let Some(wanted) = &wanted {
                if &entry.resource != wanted {
                    continue;
                }
            }
            grouped
                .entry((entry.role, entry.resource))
                .or_default()
                .push(entry.permission);
        }
        let mut set = RowSet::empty(columns);
        for ((role, resource), mut permissions) in grouped {
            permissions.sort();
            set.rows.push(vec![
                Some(role.into_bytes()),
                Some(resource.into_bytes()),
                Some(
                    encode(
                        &spacestorage_types::CqlType::Set(Box::new(
                            spacestorage_types::CqlType::Text,
                        )),
                        spacestorage_types::CqlValue::Set(
                            permissions
                                .into_iter()
                                .map(spacestorage_types::CqlValue::Text)
                                .collect(),
                        ),
                    )
                    .unwrap_or_default(),
                ),
            ]);
        }
        set
    }
}

fn encode(ty: &spacestorage_types::CqlType, value: spacestorage_types::CqlValue) -> Option<Vec<u8>> {
    value.encode(ty).ok()
}

fn collect_roles(state: &AuthState, role: &str, out: &mut BTreeSet<String>) {
    if !out.insert(role.to_string()) {
        return;
    }
    if let Some(role) = state.roles.get(role) {
        for parent in role.member_of.clone() {
            collect_roles(state, &parent, out);
        }
    }
}

fn resource_name(resource: &Resource) -> String {
    match resource {
        Resource::AllKeyspaces => "ALL KEYSPACES".into(),
        Resource::Keyspace(ks) => format!("KEYSPACE {ks}"),
        Resource::Table(table) => format!("TABLE {}", table.qualified()),
        Resource::Role(role) => format!("ROLE {role}"),
    }
}

fn resource_matches(granted: &str, requested: &str) -> bool {
    if granted.eq_ignore_ascii_case(requested) {
        return true;
    }
    if granted.eq_ignore_ascii_case("ALL KEYSPACES") {
        return true;
    }
    // `KEYSPACE ks` covers `TABLE ks.*`.
    if let Some(ks) = granted
        .strip_prefix("KEYSPACE ")
        .or_else(|| granted.strip_prefix("keyspace "))
    {
        let prefix = format!("TABLE {ks}.");
        if requested.starts_with(&prefix) || requested.eq_ignore_ascii_case(&format!("KEYSPACE {ks}")) {
            return true;
        }
    }
    false
}

fn hash_password(password: &str) -> String {
    let salt = format!("{:032x}", uuid::Uuid::new_v4().as_u128());
    let hash = sha256_hex(format!("{salt}{password}").as_bytes());
    format!("{salt}:{hash}")
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_hash_roundtrips() {
        let hash = hash_password("secret");
        let (salt, expected) = hash.split_once(':').unwrap();
        assert_eq!(sha256_hex(format!("{salt}secret").as_bytes()), expected);
        assert_ne!(sha256_hex(format!("{salt}other").as_bytes()), expected);
    }

    #[test]
    fn resource_matching_covers_children() {
        assert!(resource_matches("ALL KEYSPACES", "TABLE a.b"));
        assert!(resource_matches("KEYSPACE a", "TABLE a.b"));
        assert!(!resource_matches("KEYSPACE a", "TABLE b.b"));
        assert!(resource_matches("TABLE a.b", "TABLE a.b"));
    }

    fn production_record(
        login: &str,
        password: &str,
        cluster_admin: bool,
        namespace_binding: Option<uuid::Uuid>,
    ) -> PrincipalRecord {
        let mut record = PrincipalRecord {
            id: uuid::Uuid::new_v4(),
            login: spacestorage_authz::LoginName::parse(login).unwrap(),
            scram: spacestorage_authz::principal::ScramVerifier {
                salt: vec![1, 2, 3],
                iterations: spacestorage_authz::SCRAM_ITERATIONS_DEFAULT,
                stored_key: vec![4],
                server_key: vec![5],
            },
            basic: None,
            digest_ha1: Default::default(),
            credential_generation: 1,
            enabled: true,
            bootstrap: false,
            namespace_binding,
            cluster_admin,
        };
        record.set_password(password, &[], vec![7; 16], 2048);
        record
    }

    fn production_with(
        records: Vec<PrincipalRecord>,
    ) -> (Arc<ProductionAuth>, Arc<Tenancy>, uuid::Uuid) {
        use spacestorage_authz::Verb;
        let principals = Arc::new(PrincipalStore::new());
        for record in records {
            principals.insert(record);
        }
        let tenancy = Arc::new(Tenancy::new());
        let demo = tenancy
            .registry
            .lock()
            .create(Verb::CLUSTER_ADMIN.bits(), "demo")
            .unwrap()
            .id;
        tenancy
            .registry
            .lock()
            .create(Verb::CLUSTER_ADMIN.bits(), "other")
            .unwrap();
        (
            Arc::new(ProductionAuth::new(principals, Arc::clone(&tenancy))),
            tenancy,
            demo,
        )
    }

    #[test]
    fn production_bind_namespace_never_falls_back_to_demo() {
        let (auth, _tenancy, _demo) = production_with(vec![production_record(
            "clusteradmin",
            "s3cret",
            true,
            None,
        )]);
        let err = auth
            .bind_namespace("clusteradmin", None)
            .expect_err("admin without a binding or requested keyspace must fail closed");
        assert!(err.contains("unprovisioned"), "{err}");
        assert_eq!(
            auth.bind_namespace("clusteradmin", Some("demo")).unwrap(),
            "demo"
        );
        assert!(auth
            .bind_namespace("clusteradmin", Some("ghost"))
            .is_err());
    }

    #[test]
    fn tenant_named_admin_is_not_cluster_admin_in_production() {
        let (_auth, tenancy, demo) = production_with(Vec::new());
        let principals = Arc::new(PrincipalStore::new());
        principals.insert(production_record("admin", "tenant-secret", false, Some(demo)));
        let auth = ProductionAuth::new(principals, Arc::clone(&tenancy));
        assert!(!auth.is_cluster_admin("admin"));
        assert_eq!(auth.bind_namespace("admin", None).unwrap(), "demo");
        let err = auth
            .bind_namespace("admin", Some("other"))
            .expect_err("tenant login `admin` stays in its bound namespace");
        assert!(err.contains("AccessDenied"), "{err}");
        let root = tempfile::tempdir().unwrap();
        let store = AuthStore::load_with(root.path(), Some(Arc::new(auth))).unwrap();
        assert!(store.roles().iter().all(|role| role.name != "cassandra"));
        assert!(!store.authorize(Some("admin"), "CREATE", "roles"));
    }

    #[test]
    fn production_disabled_principal_fails_closed() {
        let mut record = production_record("tenant", "secret", false, None);
        record.enabled = false;
        let (auth, _tenancy, _demo) = production_with(vec![record]);
        assert!(auth.principal("tenant").is_none());
        assert!(auth.authenticate("tenant", "secret").is_none());
        assert!(auth.bind_namespace("tenant", None).is_err());
    }
}
