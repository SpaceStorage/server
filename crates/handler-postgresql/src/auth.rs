//! SCRAM-SHA-256 (RFC 5802) for first-binary PostgreSQL auth.

use hmac::{Hmac, Mac};
use pbkdf2::pbkdf2_hmac;
use rand::RngCore;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use spacestorage_authz::PrincipalStore;
use std::collections::HashMap;
use std::sync::Arc;

type HmacSha256 = Hmac<Sha256>;

const ITERATIONS: u32 = 4096;

#[derive(Clone, Default)]
pub struct UserStore {
    /// login → (secret, namespace) — lab/bootstrap mode only.
    users: HashMap<String, (String, String)>,
    /// Production mode: projected cluster principals + tenancy bindings.
    production: Option<(Arc<PrincipalStore>, Arc<spacestorage_tenancy::Tenancy>)>,
}

impl std::fmt::Debug for UserStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UserStore")
            .field("users", &self.users.len())
            .field("production", &self.production.is_some())
            .finish()
    }
}

impl UserStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn production(
        principals: Arc<PrincipalStore>,
        tenancy: Arc<spacestorage_tenancy::Tenancy>,
    ) -> Self {
        Self {
            users: HashMap::new(),
            production: Some((principals, tenancy)),
        }
    }

    pub fn is_production(&self) -> bool {
        self.production.is_some()
    }

    pub fn with_user(
        mut self,
        login: impl Into<String>,
        secret: impl Into<String>,
        ns: impl Into<String>,
    ) -> Self {
        self.users.insert(login.into(), (secret.into(), ns.into()));
        self
    }

    pub fn demo() -> Self {
        Self::new().with_user("demo", "demo", "demo")
    }

    pub fn get(&self, login: &str) -> Option<&(String, String)> {
        self.users.get(login)
    }

    pub fn namespace_of(&self, login: &str) -> Option<String> {
        if let Some((principals, tenancy)) = &self.production {
            let record = principals.get(login)?;
            if !record.enabled {
                return None;
            }
            let id = record.namespace_binding?;
            return tenancy
                .registry
                .lock()
                .get_by_id(id)
                .map(|ns| ns.name.clone());
        }
        self.users.get(login).map(|(_, ns)| ns.clone())
    }

    /// Explicit cluster-admin grant. In production this requires an enabled
    /// projected principal with `cluster_admin = true`; a tenant principal
    /// whose login happens to be `admin` is not privileged. In the lab store
    /// only the built-in `admin` login is treated as cluster admin.
    /// Production sessions re-check this on every request so disable takes
    /// effect without dropping the TCP connection (`031` FR-009).
    pub fn principal_still_enabled(&self, login: &str) -> bool {
        if let Some((principals, _)) = &self.production {
            return principals.get(login).is_some_and(|record| record.enabled);
        }
        self.users.contains_key(login)
    }

    /// Id and credential generation captured when SCRAM succeeds.
    pub fn principal_session(&self, login: &str) -> Option<(uuid::Uuid, u64)> {
        let (principals, _) = self.production.as_ref()?;
        let record = principals.get(login)?;
        Some((record.id, record.credential_generation))
    }

    /// `014` FR-016: later messages require the same id, enablement, and generation.
    pub fn principal_session_still_valid(&self, id: uuid::Uuid, generation: u64) -> bool {
        let Some((principals, _)) = &self.production else {
            return true;
        };
        spacestorage_authz::session_still_valid(principals, id, generation).is_some()
    }

    pub fn is_cluster_admin(&self, login: &str) -> bool {
        if let Some((principals, _tenancy)) = &self.production {
            return principals
                .get(login)
                .filter(|record| record.enabled)
                .map(|record| record.cluster_admin)
                .unwrap_or(false);
        }
        login == "admin"
    }
}

/// After SCRAM succeeds. `28000` is `replication` on a tenant protocol; `42501` is an unbound non-admin.
pub fn refuse_tenant_login(
    login: &str,
    bound_namespace: Option<&str>,
) -> Result<(), (String, String)> {
    refuse_tenant_login_with_admin(login == "admin", login, bound_namespace)
}

/// Same as [`refuse_tenant_login`] with an explicit authenticated
/// cluster-admin grant instead of the login string.
pub fn refuse_tenant_login_with_admin(
    admin_granted: bool,
    login: &str,
    bound_namespace: Option<&str>,
) -> Result<(), (String, String)> {
    match spacestorage_tenancy::admit_tenant_login_with_admin(
        admin_granted,
        login,
        bound_namespace,
    ) {
        Ok(()) => Ok(()),
        Err(err) => {
            let code = if matches!(
                err,
                spacestorage_tenancy::TenancyError::ReplicationNotTenant
            ) {
                "28000"
            } else {
                "42501"
            };
            Err((code.to_string(), err.to_string()))
        }
    }
}

/// A namespace-bound principal may open only that PostgreSQL database.
/// A cluster-admin grant is the only first-binary cross-namespace exception.
pub fn refuse_database_open(
    login: &str,
    bound_namespace: Option<&str>,
    requested_database: &str,
) -> Result<(), (String, String)> {
    refuse_database_open_with_admin(login == "admin", login, bound_namespace, requested_database)
}

/// Same as [`refuse_database_open`] with an explicit authenticated
/// cluster-admin grant. A tenant principal named `admin` is still bound to its
/// own database in production.
pub fn refuse_database_open_with_admin(
    admin_granted: bool,
    login: &str,
    bound_namespace: Option<&str>,
    requested_database: &str,
) -> Result<(), (String, String)> {
    refuse_tenant_login_with_admin(admin_granted, login, bound_namespace)?;
    if admin_granted || bound_namespace == Some(requested_database) {
        Ok(())
    } else {
        Err((
            "42501".into(),
            format!("AccessDenied{{verb=bind, datatype=database, namespace={requested_database}}}"),
        ))
    }
}

#[derive(Debug)]
pub struct ScramExchange {
    pub username: String,
    pub client_nonce: String,
    pub server_nonce: String,
    pub salt: Vec<u8>,
    pub stored_key: Vec<u8>,
    pub server_key: Vec<u8>,
    pub auth_message_prefix: String,
}

pub fn begin_scram(
    store: &UserStore,
    client_first: &str,
) -> Result<(ScramExchange, String), String> {
    // client-first-message: n,,n=<user>,r=<nonce>
    let bare = client_first
        .strip_prefix("n,,")
        .or_else(|| client_first.strip_prefix("y,,"))
        .unwrap_or(client_first);
    let mut username = String::new();
    let mut client_nonce = String::new();
    for part in bare.split(',') {
        if let Some(u) = part.strip_prefix("n=") {
            username = sasl_decode(u);
        } else if let Some(r) = part.strip_prefix("r=") {
            client_nonce = r.to_string();
        }
    }
    if username.is_empty() || client_nonce.is_empty() {
        return Err("invalid client-first".into());
    }
    let mut server_suffix = [0u8; 18];
    rand::thread_rng().fill_bytes(&mut server_suffix);
    let server_nonce = format!("{}{}", client_nonce, base64_encode(&server_suffix));

    let (salt, iterations, stored_key, server_key) = if let Some((principals, _tenancy)) =
        &store.production
    {
        let record = principals
            .get(&username)
            .filter(|record| record.enabled)
            .ok_or_else(|| "unknown user".to_string())?;
        (
            record.scram.salt.clone(),
            record.scram.iterations,
            record.scram.stored_key.clone(),
            record.scram.server_key.clone(),
        )
    } else {
        let (secret, _ns) = store
            .get(&username)
            .cloned()
            .ok_or_else(|| "unknown user".to_string())?;
        let mut salt = vec![0u8; 16];
        rand::thread_rng().fill_bytes(&mut salt);
        let mut salted = [0u8; 32];
        pbkdf2_hmac::<Sha256>(secret.as_bytes(), &salt, ITERATIONS, &mut salted);
        let client_key = hmac_sha256(&salted, b"Client Key");
        let stored_key = Sha256::digest(&client_key).to_vec();
        let server_key = hmac_sha256(&salted, b"Server Key");
        (salt, ITERATIONS, stored_key, server_key)
    };

    let server_first = format!(
        "r={},s={},i={}",
        server_nonce,
        base64_encode(&salt),
        iterations
    );
    let exch = ScramExchange {
        auth_message_prefix: format!("{bare},{server_first}"),
        username,
        client_nonce,
        server_nonce,
        salt,
        stored_key,
        server_key,
    };
    Ok((exch, server_first))
}

pub fn finish_scram(exch: &ScramExchange, client_final: &str) -> Result<String, String> {
    // client-final: c=biws,r=<nonce>,p=<proof>
    let mut channel = String::new();
    let mut nonce = String::new();
    let mut proof_b64 = String::new();
    for part in client_final.split(',') {
        if let Some(c) = part.strip_prefix("c=") {
            channel = c.to_string();
        } else if let Some(r) = part.strip_prefix("r=") {
            nonce = r.to_string();
        } else if let Some(p) = part.strip_prefix("p=") {
            proof_b64 = p.to_string();
        }
    }
    if nonce != exch.server_nonce {
        return Err("nonce mismatch".into());
    }
    let client_final_without_proof = format!("c={channel},r={nonce}");
    let auth_message = format!(
        "{},{}",
        exch.auth_message_prefix, client_final_without_proof
    );

    let client_signature = hmac_sha256(&exch.stored_key, auth_message.as_bytes());
    let proof = base64_decode(&proof_b64).map_err(|_| "bad proof".to_string())?;
    if proof.len() != client_signature.len() {
        return Err("proof length".into());
    }
    let mut recovered = proof.clone();
    for (a, b) in recovered.iter_mut().zip(client_signature.iter()) {
        *a ^= *b;
    }
    let recovered_stored = Sha256::digest(&recovered);
    // Constant-time: a byte-wise `!=` would leak the stored key through timing.
    if recovered_stored.len() != exch.stored_key.len()
        || recovered_stored
            .as_slice()
            .ct_eq(exch.stored_key.as_slice())
            .unwrap_u8()
            != 1
    {
        return Err("SCRAM proof invalid".into());
    }

    let server_signature = hmac_sha256(&exch.server_key, auth_message.as_bytes());
    Ok(format!("v={}", base64_encode(&server_signature)))
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("hmac key");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

fn sasl_decode(s: &str) -> String {
    s.replace("=2C", ",").replace("=3D", "=")
}

fn base64_encode(data: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            T[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn base64_decode(s: &str) -> Result<Vec<u8>, ()> {
    fn val(c: u8) -> Result<u8, ()> {
        match c {
            b'A'..=b'Z' => Ok(c - b'A'),
            b'a'..=b'z' => Ok(c - b'a' + 26),
            b'0'..=b'9' => Ok(c - b'0' + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err(()),
        }
    }
    let bytes: Vec<u8> = s.bytes().filter(|b| *b != b'=').collect();
    let mut out = Vec::new();
    for chunk in bytes.chunks(4) {
        if chunk.len() < 2 {
            return Err(());
        }
        let a = val(chunk[0])? as u32;
        let b = val(chunk[1])? as u32;
        let c = if chunk.len() > 2 {
            val(chunk[2])? as u32
        } else {
            0
        };
        let d = if chunk.len() > 3 {
            val(chunk[3])? as u32
        } else {
            0
        };
        let n = (a << 18) | (b << 12) | (c << 6) | d;
        out.push(((n >> 16) & 0xff) as u8);
        if chunk.len() > 2 {
            out.push(((n >> 8) & 0xff) as u8);
        }
        if chunk.len() > 3 {
            out.push((n & 0xff) as u8);
        }
    }
    Ok(out)
}

/// Shared handle for auth.
pub type SharedUsers = Arc<UserStore>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replication_login_is_not_a_tenant() {
        let (code, msg) = refuse_tenant_login("replication", Some("demo")).unwrap_err();
        assert_eq!(code, "28000");
        assert!(msg.contains("ReplicationNotTenant"), "{msg}");
    }

    fn production_principal(
        login: &str,
        namespace_binding: Option<uuid::Uuid>,
        cluster_admin: bool,
        enabled: bool,
    ) -> spacestorage_authz::PrincipalRecord {
        let id = uuid::Uuid::new_v4();
        let mut record = spacestorage_authz::PrincipalRecord {
            id,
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
            enabled,
            bootstrap: false,
            namespace_binding,
            cluster_admin,
        };
        record.set_password("pw", &[], vec![7; 16], 2048);
        record
    }

    #[test]
    fn tenant_named_admin_is_not_cluster_admin_in_production() {
        let principals = Arc::new(PrincipalStore::new());
        let tenancy = Arc::new(spacestorage_tenancy::Tenancy::new());
        let demo = tenancy
            .registry
            .lock()
            .create(spacestorage_authz::Verb::CLUSTER_ADMIN.bits(), "demo")
            .unwrap()
            .id;
        principals.insert(production_principal("admin", Some(demo), false, true));
        principals.insert(production_principal(
            "root",
            None,
            true,
            true,
        ));
        principals.insert(production_principal(
            "disabled_admin",
            None,
            true,
            false,
        ));
        let users = UserStore::production(Arc::clone(&principals), Arc::clone(&tenancy));
        assert!(!users.is_cluster_admin("admin"));
        assert_eq!(users.namespace_of("admin").as_deref(), Some("demo"));
        assert!(users.is_cluster_admin("root"));
        assert!(!users.is_cluster_admin("disabled_admin"));
        assert!(!users.is_cluster_admin("missing"));

        assert!(refuse_database_open_with_admin(
            false,
            "admin",
            Some("demo"),
            "demo"
        )
        .is_ok());
        let (code, message) =
            refuse_database_open_with_admin(false, "admin", Some("demo"), "other").unwrap_err();
        assert_eq!(code, "42501");
        assert!(message.contains("AccessDenied"), "{message}");
        assert!(refuse_database_open_with_admin(true, "root", None, "other").is_ok());
        assert!(refuse_tenant_login_with_admin(false, "admin", None).is_err());
    }

    #[test]
    fn bound_demo_and_admin_are_admitted() {
        assert!(refuse_tenant_login("demo", Some("demo")).is_ok());
        assert!(refuse_tenant_login("admin", None).is_ok());
    }

    #[test]
    fn unbound_login_is_permission_denied() {
        let (code, msg) = refuse_tenant_login("reader", None).unwrap_err();
        assert_eq!(code, "42501");
        assert!(msg.contains("AccessDenied"), "{msg}");
    }

    #[test]
    fn bound_principal_cannot_open_sibling_but_admin_can() {
        assert!(refuse_database_open("demo", Some("acme"), "acme").is_ok());
        assert_eq!(
            refuse_database_open("demo", Some("acme"), "other")
                .unwrap_err()
                .0,
            "42501"
        );
        assert!(refuse_database_open("admin", None, "other").is_ok());
    }
}
