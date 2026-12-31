//! Request authentication and authorization (`T187`; `FR-OS-005/1401/1410`).
//!
//! The model reuses the existing identity primitives rather than inventing a
//! second one:
//!
//! * a Basic credential is verified against
//!   [`spacestorage_authz::PrincipalStore`] — the same `014` record
//!   `handler-webdav` uses;
//! * a bearer token and an API key resolve through
//!   [`spacestorage_authz::AccessKeyStore`] — the same key registry S3 uses;
//! * a login's roles, index patterns and cluster privileges come from
//!   [`RoleRegistry`] (`roles.rs`);
//! * decisions and attempts land in [`AuditSink`] (`audit.rs`).
//!
//! There is no `demo:demo` here. The compatibility credential lives only in the
//! handler's no-store path, so a node that wires this model refuses it (T194).

pub mod audit;
pub mod roles;

use std::collections::HashMap;
use std::sync::Arc;

use spacestorage_authz::principal::ScramVerifier;
use spacestorage_authz::{
    AccessKeyRecord, AccessKeyStore, DigestHa1ByRealm, LoginName, PrincipalRecord,
    PrincipalStore, Verb, SCRAM_ITERATIONS_DEFAULT,
};
use uuid::Uuid;

pub use audit::{AuditDomain, AuditEvent, AuditOutcome, AuditSink};
pub use roles::{
    pattern_matches, Action, Denial, IndexPermission, Privilege, Role, RoleRegistry,
};

/// How the request proved its identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialKind {
    Basic,
    Bearer,
    ApiKey,
}

impl CredentialKind {
    pub fn name(self) -> &'static str {
        match self {
            CredentialKind::Basic => "basic",
            CredentialKind::Bearer => "bearer",
            CredentialKind::ApiKey => "api_key",
        }
    }
}

/// A successfully authenticated caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    pub login: String,
    pub kind: CredentialKind,
    /// The access-key id when the credential was a key or bearer token.
    pub access_key: Option<String>,
    /// The roles the registry resolves for this login at request time.
    pub roles: Vec<String>,
    /// Verbatim grant bits carried by an access key (`014`), if any.
    pub grants: Option<u16>,
}

/// A refused credential. The reason is safe to place in a `401` envelope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthError {
    pub reason: &'static str,
}

impl AuthError {
    fn missing() -> Self {
        Self {
            reason: "missing authentication credentials for REST request",
        }
    }

    fn scheme() -> Self {
        Self {
            reason: "the Authorization header does not carry a supported scheme",
        }
    }

    fn malformed() -> Self {
        Self {
            reason: "the Authorization credential is malformed",
        }
    }

    fn rejected() -> Self {
        Self {
            reason: "the supplied credentials are not valid",
        }
    }
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.reason)
    }
}

/// The one security model an engine shares across connections.
pub struct SecurityModel {
    principals: Arc<PrincipalStore>,
    keys: Arc<AccessKeyStore>,
    roles: Arc<RoleRegistry>,
    audit: Arc<AuditSink>,
    /// The namespace authority the handler already threads through; kept here
    /// so a security-aware caller can ask it whether a namespace exists without
    /// opening a second registry.
    tenancy: Option<Arc<spacestorage_tenancy::Tenancy>>,
}

impl Default for SecurityModel {
    fn default() -> Self {
        Self::new()
    }
}

impl SecurityModel {
    /// An empty identity store with the built-in roles and a fresh audit sink.
    pub fn new() -> Self {
        Self {
            principals: Arc::new(PrincipalStore::new()),
            keys: Arc::new(AccessKeyStore::new()),
            roles: Arc::new(RoleRegistry::with_builtins()),
            audit: Arc::new(AuditSink::default()),
            tenancy: None,
        }
    }

    /// Build from caller-owned parts (shared with another protocol's store).
    pub fn with_parts(
        principals: Arc<PrincipalStore>,
        keys: Arc<AccessKeyStore>,
        roles: Arc<RoleRegistry>,
        audit: Arc<AuditSink>,
    ) -> Self {
        Self {
            principals,
            keys,
            roles,
            audit,
            tenancy: None,
        }
    }

    /// Attach the namespace authority the handler already owns.
    pub fn with_tenancy(mut self, tenancy: Arc<spacestorage_tenancy::Tenancy>) -> Self {
        self.tenancy = Some(tenancy);
        self
    }

    pub fn tenancy(&self) -> Option<&Arc<spacestorage_tenancy::Tenancy>> {
        self.tenancy.as_ref()
    }

    pub fn principals(&self) -> &PrincipalStore {
        &self.principals
    }

    pub fn keys(&self) -> &AccessKeyStore {
        &self.keys
    }

    pub fn roles(&self) -> &RoleRegistry {
        &self.roles
    }

    pub fn audit(&self) -> &AuditSink {
        &self.audit
    }

    /// Provision a Basic principal in the shared `014` store and return the
    /// record. The caller maps the login onto a role separately.
    pub fn provision_basic(&self, login: &str, password: &str) -> PrincipalRecord {
        let id = Uuid::new_v4();
        let mut record = PrincipalRecord {
            id,
            login: LoginName::parse(login).expect("a valid login"),
            scram: ScramVerifier {
                salt: id.as_bytes().to_vec(),
                iterations: SCRAM_ITERATIONS_DEFAULT,
                stored_key: vec![0u8; 32],
                server_key: vec![0u8; 32],
            },
            basic: None,
            digest_ha1: DigestHa1ByRealm::default(),
            credential_generation: 1,
            enabled: true,
            bootstrap: false,
            namespace_binding: None,
            cluster_admin: false,
        };
        record.set_password(password, &[], id.as_bytes().to_vec(), 4096);
        self.principals.insert(record.clone());
        record
    }

    /// Resolve an HTTP `Authorization` header to a [`Principal`].
    pub fn authenticate(
        &self,
        headers: &HashMap<String, String>,
    ) -> Result<Principal, AuthError> {
        let header = match headers.get("authorization") {
            Some(header) => header,
            None => {
                self.record_authn_failure(None, "missing");
                return Err(AuthError::missing());
            }
        };
        let (scheme, value) = match header.split_once(' ') {
            Some(parts) if !parts.1.trim().is_empty() => parts,
            _ => {
                self.record_authn_failure(None, "malformed");
                return Err(AuthError::malformed());
            }
        };
        let result = match scheme.to_ascii_lowercase().as_str() {
            "basic" => self.authenticate_basic(value.trim()),
            "bearer" => self.authenticate_bearer(value.trim()),
            "apikey" => self.authenticate_api_key(value.trim()),
            _ => Err(AuthError::scheme()),
        };
        match &result {
            Ok(principal) => {
                self.audit.record(
                    AuditDomain::Authn,
                    principal.kind.name(),
                    AuditOutcome::Success,
                    Some(principal.login.clone()),
                    principal.access_key.clone(),
                    format!(
                        "authenticated [{}] with [{}] and roles {:?}",
                        principal.login,
                        principal.kind.name(),
                        principal.roles
                    ),
                );
            }
            Err(error) => {
                self.record_authn_failure(None, error.reason);
            }
        }
        result
    }

    fn authenticate_basic(&self, value: &str) -> Result<Principal, AuthError> {
        let decoded = decode_base64(value).ok_or_else(AuthError::malformed)?;
        let text = String::from_utf8(decoded).map_err(|_| AuthError::malformed())?;
        let (login, password) = text.split_once(':').ok_or_else(AuthError::malformed)?;
        let record = self
            .principals
            .authenticate(login, password)
            .ok_or_else(AuthError::rejected)?;
        self.ensure_roles_for_login(record.login.as_str());
        Ok(self.principal_from(record.login.as_str(), CredentialKind::Basic, None, None))
    }

    fn authenticate_bearer(&self, token: &str) -> Result<Principal, AuthError> {
        let record = self
            .keys
            .lookup_session(token)
            .ok_or_else(AuthError::rejected)?;
        if !self.principal_is_enabled(&record.login) {
            return Err(AuthError::rejected());
        }
        self.ensure_roles_for_login(&record.login);
        Ok(self.principal_from(
            &record.login,
            CredentialKind::Bearer,
            Some(record.access_key_id),
            Some(record.grants.bits()),
        ))
    }

    fn authenticate_api_key(&self, value: &str) -> Result<Principal, AuthError> {
        let decoded = decode_base64(value).ok_or_else(AuthError::malformed)?;
        let text = String::from_utf8(decoded).map_err(|_| AuthError::malformed())?;
        let (key_id, secret) = text.split_once(':').ok_or_else(AuthError::malformed)?;
        let record = self.keys.lookup(key_id).ok_or_else(AuthError::rejected)?;
        if !Self::secrets_equal(&record.secret, secret) {
            return Err(AuthError::rejected());
        }
        if !self.principal_is_enabled(&record.login) {
            return Err(AuthError::rejected());
        }
        self.ensure_roles_for_login(&record.login);
        Ok(self.principal_from(
            &record.login,
            CredentialKind::ApiKey,
            Some(record.access_key_id),
            Some(record.grants.bits()),
        ))
    }

    fn principal_is_enabled(&self, login: &str) -> bool {
        self.principals
            .get(login)
            .is_some_and(|record| record.enabled)
    }

    /// Derive a default role mapping from a projected cluster principal when
    /// the caller has not configured one explicitly. Production nodes share
    /// the cluster `PrincipalStore`, which does not carry OpenSearch roles.
    fn ensure_roles_for_login(&self, login: &str) {
        if !self.roles.roles_for(login).is_empty() {
            return;
        }
        let Some(record) = self.principals.get(login) else {
            return;
        };
        if !record.enabled {
            return;
        }
        if record.cluster_admin {
            self.roles.map_role(login, "all_access");
        } else if record.namespace_binding.is_some() {
            self.roles.map_role(login, "write_all");
            self.roles.map_role(login, "cluster_monitor");
        }
    }

    fn principal_from(
        &self,
        login: &str,
        kind: CredentialKind,
        access_key: Option<String>,
        grants: Option<u16>,
    ) -> Principal {
        Principal {
            login: login.to_string(),
            kind,
            access_key,
            roles: self.roles.roles_for(login),
            grants,
        }
    }

    fn secrets_equal(expected: &str, presented: &str) -> bool {
        let expected = expected.as_bytes();
        let presented = presented.as_bytes();
        if expected.len() != presented.len() {
            return false;
        }
        expected
            .iter()
            .zip(presented.iter())
            .fold(0u8, |acc, (left, right)| acc | (left ^ right))
            == 0
    }

    fn record_authn_failure(&self, principal: Option<String>, detail: &str) {
        self.audit.record(
            AuditDomain::Authn,
            "authentication",
            AuditOutcome::Failure,
            principal,
            None,
            detail.to_string(),
        );
    }

    /// The authorization decision, recorded when it is a denial.
    pub fn authorize(&self, principal: &Principal, action: &Action) -> Result<(), Denial> {
        match self.roles.evaluate(&principal.login, action) {
            Ok(()) => Ok(()),
            Err(denial) => {
                self.audit.record(
                    AuditDomain::Authz,
                    action.privilege.name(),
                    AuditOutcome::Denied,
                    Some(principal.login.clone()),
                    Some(action.resource()),
                    denial.message(),
                );
                Err(denial)
            }
        }
    }

    /// Record a served route under its audit domain (the handler calls this
    /// once per completed request).
    pub fn record_served(
        &self,
        principal: Option<&Principal>,
        domain: AuditDomain,
        action: impl Into<String>,
        resource: Option<String>,
        outcome: AuditOutcome,
    ) {
        self.audit.record(
            domain,
            action,
            outcome,
            principal.map(|principal| principal.login.clone()),
            resource,
            "route served".to_string(),
        );
    }

    /// Issue a bearer session token on the shared access-key registry.
    pub fn issue_bearer(&self, login: &str, token: &str) -> AccessKeyRecord {
        self.keys.issue(
            format!("bearer-{login}"),
            token,
            None,
            Some(token.to_string()),
            Verb::READ,
            login,
        )
    }
}

/// Decode standard Base64 (no URL alphabet, optional padding). Kept local so
/// the security model does not grow a new crate dependency for one loop.
fn decode_base64(text: &str) -> Option<Vec<u8>> {
    fn value(byte: u8) -> Option<u8> {
        match byte {
            b'A'..=b'Z' => Some(byte - b'A'),
            b'a'..=b'z' => Some(byte - b'a' + 26),
            b'0'..=b'9' => Some(byte - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes: Vec<u8> = text
        .bytes()
        .filter(|byte| *byte != b'=' && !byte.is_ascii_whitespace())
        .collect();
    if bytes.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        if chunk.len() < 2 {
            return None;
        }
        let a = value(chunk[0])? as u32;
        let b = value(chunk[1])? as u32;
        let c = match chunk.get(2) {
            Some(byte) => value(*byte)? as u32,
            None => 0,
        };
        let d = match chunk.get(3) {
            Some(byte) => value(*byte)? as u32,
            None => 0,
        };
        let number = (a << 18) | (b << 12) | (c << 6) | d;
        out.push((number >> 16) as u8);
        if chunk.len() > 2 {
            out.push((number >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(number as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model() -> SecurityModel {
        let model = SecurityModel::new();
        model.provision_basic("alice", "s3cret");
        model.roles().map_role("alice", "read_all");
        model
    }

    fn header(scheme: &str, value: &str) -> HashMap<String, String> {
        let mut headers = HashMap::new();
        headers.insert("authorization".into(), format!("{scheme} {value}"));
        headers
    }

    #[test]
    fn basic_resolves_the_shared_principal_store() {
        let model = model();
        // `alice:s3cret`
        let principal = model
            .authenticate(&header("Basic", "YWxpY2U6czNjcmV0"))
            .expect("valid basic credential");
        assert_eq!(principal.login, "alice");
        assert_eq!(principal.kind, CredentialKind::Basic);
        assert_eq!(principal.roles, vec!["read_all"]);
        assert!(model
            .authorize(
                &principal,
                &Action::index(Privilege::IndicesRead, Some("logs".into()))
            )
            .is_ok());
        assert!(model
            .authorize(
                &principal,
                &Action::index(Privilege::IndicesWrite, Some("logs".into()))
            )
            .is_err());
    }

    #[test]
    fn demo_demo_is_not_a_hardcoded_credential() {
        let model = model();
        // `demo:demo` is a syntactically valid Basic credential but the shared
        // store has no such principal, so it is refused.
        assert!(model
            .authenticate(&header("Basic", "ZGVtbzpkZW1v"))
            .is_err());
    }

    #[test]
    fn bearer_and_api_key_resolve_the_shared_key_registry() {
        let model = model();
        model.issue_bearer("alice", "session-token");
        let bearer = model
            .authenticate(&header("Bearer", "session-token"))
            .expect("bearer token");
        assert_eq!(bearer.kind, CredentialKind::Bearer);
        assert_eq!(bearer.login, "alice");

        model.keys().issue(
            "key-1",
            "sekrit",
            None,
            None,
            Verb::READ,
            "alice",
        );
        // Base64 of `key-1:sekrit`.
        let api_key = model
            .authenticate(&header("ApiKey", "a2V5LTE6c2Vrcml0"))
            .expect("api key");
        assert_eq!(api_key.kind, CredentialKind::ApiKey);
        assert_eq!(api_key.access_key.as_deref(), Some("key-1"));
        // A wrong secret is refused, not silently accepted.
        assert!(model
            .authenticate(&header("ApiKey", "a2V5LTE6d3Jvbmc="))
            .is_err());
    }

    #[test]
    fn a_denial_is_recorded_in_the_authorization_domain() {
        let model = model();
        let principal = model
            .authenticate(&header("Basic", "YWxpY2U6czNjcmV0"))
            .expect("valid credential");
        let error = model
            .authorize(
                &principal,
                &Action::index(Privilege::IndicesWrite, Some("logs".into())),
            )
            .expect_err("read_all cannot write");
        assert_eq!(error.privilege, "indices:data/write/*");
        let events = model.audit().list(Some(AuditDomain::Authz));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].outcome, AuditOutcome::Denied);
        assert_eq!(events[0].principal.as_deref(), Some("alice"));
        assert_eq!(events[0].resource.as_deref(), Some("logs"));
    }

    #[test]
    fn missing_and_malformed_credentials_are_refused_and_audited() {
        let model = model();
        assert!(model.authenticate(&HashMap::new()).is_err());
        assert!(model.authenticate(&header("Basic", "not-base64!!")).is_err());
        assert!(model.authenticate(&header("Digest", "x")).is_err());
        let failures = model.audit().list(Some(AuditDomain::Authn));
        assert!(failures
            .iter()
            .all(|event| event.outcome == AuditOutcome::Failure));
        assert_eq!(failures.len(), 3);
    }
}
