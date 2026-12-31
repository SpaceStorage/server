//! Principal id, login, and record shapes (014 foundational stubs).

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

pub type PrincipalId = Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LoginName(String);

impl LoginName {
    pub fn parse(s: &str) -> Result<Self, &'static str> {
        if s.is_empty() || s.len() > 63 {
            return Err("login length");
        }
        let mut chars = s.chars();
        let first = chars.next().ok_or("login empty")?;
        if !first.is_ascii_alphabetic() {
            return Err("login must start with letter");
        }
        if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err("login charset");
        }
        Ok(Self(s.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScramVerifier {
    pub salt: Vec<u8>,
    pub iterations: u32,
    pub stored_key: Vec<u8>,
    pub server_key: Vec<u8>,
}

impl ScramVerifier {
    /// Derive the RFC 5802 / RFC 7677 SCRAM-SHA-256 verifier from a plaintext
    /// password (`026` T023). `stored_key = H(ClientKey)` and
    /// `server_key = HMAC(SaltedPassword, "Server Key")`.
    pub fn derive(password: &str, salt: Vec<u8>, iterations: u32) -> Self {
        use hmac::{Hmac, Mac};
        use sha2::{Digest, Sha256};

        let mut salted = [0u8; 32];
        pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), &salt, iterations, &mut salted);

        let mut mac = Hmac::<Sha256>::new_from_slice(&salted).expect("HMAC accepts any key length");
        mac.update(b"Client Key");
        let client_key = mac.finalize().into_bytes();
        let stored_key = Sha256::digest(client_key).to_vec();

        let mut mac = Hmac::<Sha256>::new_from_slice(&salted).expect("HMAC accepts any key length");
        mac.update(b"Server Key");
        let server_key = mac.finalize().into_bytes().to_vec();

        Self {
            salt,
            iterations,
            stored_key,
            server_key,
        }
    }
}

/// Basic-auth password verifier (PBKDF2-HMAC-SHA256) on the shared `014`
/// credential record (022 T014; contracts/auth.md — "Basic password verifier").
/// The salted SCRAM verifier cannot yield a plaintext check, so Basic needs its
/// own one-way verifier; this is the same store, not a WebDAV-private DB (R5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BasicVerifier {
    pub salt: Vec<u8>,
    pub iterations: u32,
    pub password_hash: Vec<u8>,
}

impl BasicVerifier {
    /// Derive a verifier from a plaintext password (`014` bootstrap / rotation).
    pub fn derive(password: &str, salt: Vec<u8>, iterations: u32) -> Self {
        let mut password_hash = vec![0u8; 32];
        pbkdf2::pbkdf2_hmac::<sha2::Sha256>(
            password.as_bytes(),
            &salt,
            iterations,
            &mut password_hash,
        );
        Self {
            salt,
            iterations,
            password_hash,
        }
    }

    /// Constant-time password check.
    pub fn verify(&self, password: &str) -> bool {
        use subtle::ConstantTimeEq;
        let mut out = vec![0u8; self.password_hash.len().max(32)];
        pbkdf2::pbkdf2_hmac::<sha2::Sha256>(
            password.as_bytes(),
            &self.salt,
            self.iterations,
            &mut out,
        );
        out[..self.password_hash.len()]
            .ct_eq(&self.password_hash[..])
            .into()
    }
}

/// Per-realm Digest HA1 = `MD5(user:realm:password)`, hex-encoded (RFC 2617;
/// 022 T014). Keyed by realm so one principal may serve several listen realms.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DigestHa1ByRealm {
    pub by_realm: BTreeMap<String, String>,
}

impl DigestHa1ByRealm {
    pub fn ha1_for(&self, realm: &str) -> Option<&str> {
        self.by_realm.get(realm).map(String::as_str)
    }

    pub fn insert(&mut self, login: &str, realm: &str, password: &str) {
        self.by_realm.insert(
            realm.to_string(),
            md5_hex(format!("{login}:{realm}:{password}").as_bytes()),
        );
    }
}

fn md5_hex(data: &[u8]) -> String {
    use md5::{Digest, Md5};
    Md5::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrincipalRecord {
    pub id: PrincipalId,
    pub login: LoginName,
    pub scram: ScramVerifier,
    /// 022 T014: Basic password verifier (shared `014` store; R5).
    #[serde(default)]
    pub basic: Option<BasicVerifier>,
    /// 022 T014: per-realm Digest HA1 (`MD5(user:realm:password)`).
    #[serde(default)]
    pub digest_ha1: DigestHa1ByRealm,
    pub credential_generation: u64,
    pub enabled: bool,
    pub bootstrap: bool,
    /// Tenant binding for protocol credentials (`031` CC-004).
    #[serde(default)]
    pub namespace_binding: Option<Uuid>,
    #[serde(default)]
    pub cluster_admin: bool,
}

impl PrincipalRecord {
    /// 022 T014: attach a password to the record, deriving both the Basic
    /// verifier and the per-realm Digest HA1 for every realm the principal may
    /// authenticate against. Realm list is normally `[protocols.webdav.realm]`.
    ///
    /// `026` T023: the same salt and iteration count also fill the existing
    /// [`ScramVerifier`] (`salt`, `iterations`, `stored_key`, `server_key`), so
    /// `saslStart` / `saslContinue` on the MongoDB port has real keys and there
    /// is still exactly one credential store (constitution XIII).
    pub fn set_password(
        &mut self,
        password: &str,
        realms: &[&str],
        salt: Vec<u8>,
        iterations: u32,
    ) {
        self.basic = Some(BasicVerifier::derive(password, salt.clone(), iterations));
        self.digest_ha1 = DigestHa1ByRealm::default();
        let login = self.login.as_str().to_string();
        for realm in realms {
            self.digest_ha1.insert(&login, realm, password);
        }
        self.scram = ScramVerifier::derive(password, salt, iterations);
    }

    /// Verify a Basic password against the stored verifier (false when unset).
    pub fn verify_basic(&self, password: &str) -> bool {
        match &self.basic {
            Some(v) => v.verify(password),
            None => false,
        }
    }

    /// The stored Digest HA1 for `realm`, if any (used by `handler-webdav`).
    pub fn digest_ha1_for(&self, realm: &str) -> Option<&str> {
        self.digest_ha1.ha1_for(realm)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SCRAM_ITERATIONS_DEFAULT;

    fn record(login: &str) -> PrincipalRecord {
        PrincipalRecord {
            id: Uuid::nil(),
            login: LoginName::parse(login).unwrap(),
            scram: ScramVerifier {
                salt: vec![1, 2, 3],
                iterations: SCRAM_ITERATIONS_DEFAULT,
                stored_key: vec![4],
                server_key: vec![5],
            },
            basic: None,
            digest_ha1: DigestHa1ByRealm::default(),
            credential_generation: 1,
            enabled: true,
            bootstrap: false,
            namespace_binding: None,
            cluster_admin: false,
        }
    }

    #[test]
    fn basic_verifier_roundtrip() {
        let mut r = record("alice");
        r.set_password("s3cret", &["SpaceStorage"], vec![9; 16], 4096);
        assert!(r.verify_basic("s3cret"));
        assert!(!r.verify_basic("wrong"));
    }

    #[test]
    fn digest_ha1_matches_rfc2617_example() {
        // RFC 2617 §3.5: Mufasa / testrealm@host.com / "Circle Of Life".
        let mut r = record("Mufasa");
        r.set_password("Circle Of Life", &["testrealm@host.com"], vec![0; 16], 4096);
        assert_eq!(
            r.digest_ha1_for("testrealm@host.com"),
            Some("939e7578ed9e3c518a452acee763bce9")
        );
        // A realm the principal was not provisioned for yields no HA1.
        assert_eq!(r.digest_ha1_for("SpaceStorage"), None);
    }

    /// `026` T023: `set_password` also fills the SCRAM-SHA-256 verifier.
    #[test]
    fn set_password_fills_the_scram_verifier() {
        let mut r = record("alice");
        r.set_password("pencil", &[], vec![9; 16], 4096);
        assert_eq!(r.scram.salt, vec![9; 16]);
        assert_eq!(r.scram.iterations, 4096);
        assert_eq!(r.scram.stored_key.len(), 32);
        assert_eq!(r.scram.server_key.len(), 32);
        assert_ne!(r.scram.stored_key, r.scram.server_key);
        // Deterministic for the same password/salt/iterations.
        let mut again = record("alice");
        again.set_password("pencil", &[], vec![9; 16], 4096);
        assert_eq!(again.scram.stored_key, r.scram.stored_key);
        assert_eq!(again.scram.server_key, r.scram.server_key);
    }
}

/// `014` FR-016 session re-check. See [`PrincipalStore::session_still_valid`].
pub fn session_still_valid(
    store: &PrincipalStore,
    id: PrincipalId,
    generation: u64,
) -> Option<PrincipalRecord> {
    store.session_still_valid(id, generation)
}

/// Additive (`023` Phase 10, `FR-OS-005`/`FR-OS-1401`): a login-addressed view
/// over the same [`PrincipalRecord`] the `014` credential store owns. There is
/// deliberately no second identity model here — the store only answers "which
/// record has this login" and verifies that record's Basic password.
#[derive(Debug, Default)]
pub struct PrincipalStore {
    by_login: RwLock<BTreeMap<String, PrincipalRecord>>,
}

impl PrincipalStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&self, record: PrincipalRecord) {
        self.by_login
            .write()
            .insert(record.login.as_str().to_string(), record);
    }

    pub fn get(&self, login: &str) -> Option<PrincipalRecord> {
        self.by_login.read().get(login).cloned()
    }

    /// Lookup by durable principal id (session validation must not key on login).
    pub fn get_by_id(&self, id: Uuid) -> Option<PrincipalRecord> {
        self.by_login
            .read()
            .values()
            .find(|record| record.id == id)
            .cloned()
    }

    pub fn remove(&self, login: &str) -> Option<PrincipalRecord> {
        self.by_login.write().remove(login)
    }

    /// Every provisioned record (used by the read-only security API).
    pub fn list(&self) -> Vec<PrincipalRecord> {
        self.by_login.read().values().cloned().collect()
    }

    /// Verify a Basic credential. A disabled principal never authenticates.
    pub fn authenticate(&self, login: &str, password: &str) -> Option<PrincipalRecord> {
        let record = self.get(login)?;
        if !record.enabled || !record.verify_basic(password) {
            return None;
        }
        Some(record)
    }

    /// Enabled tenant principals bound to `namespace_id` (not cluster admin).
    pub fn enabled_tenant_count_for_namespace(&self, namespace_id: Uuid) -> usize {
        self.by_login
            .read()
            .values()
            .filter(|record| {
                record.enabled
                    && !record.cluster_admin
                    && record.namespace_binding == Some(namespace_id)
            })
            .count()
    }

    /// `014` FR-016 / `031` edge: an open session stays valid only while the
    /// same principal id is present, enabled, and on the credential generation
    /// captured at authentication. Lookup is by id so a login rename alone
    /// does not end the session.
    pub fn session_still_valid(&self, id: PrincipalId, generation: u64) -> Option<PrincipalRecord> {
        let record = self.get_by_id(id)?;
        (record.enabled && record.credential_generation == generation).then_some(record)
    }

    /// Replace the projection from committed cluster metadata (`031` FR-013).
    pub fn replace_all(&self, records: impl IntoIterator<Item = PrincipalRecord>) {
        let mut next = BTreeMap::new();
        for record in records {
            next.insert(record.login.as_str().to_string(), record);
        }
        *self.by_login.write() = next;
    }
}

#[cfg(test)]
mod store_tests {
    use super::*;
    use crate::SCRAM_ITERATIONS_DEFAULT;

    #[test]
    fn session_recheck_follows_id_enablement_and_generation() {
        let store = PrincipalStore::new();
        let mut rec = record("alice", "pw");
        let id = rec.id;
        store.insert(rec.clone());
        assert!(store.session_still_valid(id, 1).is_some());
        rec.login = LoginName::parse("alice2").unwrap();
        store.replace_all([rec.clone()]);
        assert!(
            store.session_still_valid(id, 1).is_some(),
            "login rename must not end the session"
        );
        rec.credential_generation = 2;
        store.replace_all([rec.clone()]);
        assert!(store.session_still_valid(id, 1).is_none());
        rec.enabled = false;
        rec.credential_generation = 1;
        store.replace_all([rec]);
        assert!(store.session_still_valid(id, 1).is_none());
    }

    fn record(login: &str, password: &str) -> PrincipalRecord {
        let mut record = PrincipalRecord {
            id: Uuid::new_v4(),
            login: LoginName::parse(login).unwrap(),
            scram: ScramVerifier {
                salt: vec![1, 2, 3],
                iterations: SCRAM_ITERATIONS_DEFAULT,
                stored_key: vec![4],
                server_key: vec![5],
            },
            basic: Some(BasicVerifier::derive(password, vec![7; 16], 2048)),
            digest_ha1: DigestHa1ByRealm::default(),
            credential_generation: 1,
            enabled: true,
            bootstrap: false,
            namespace_binding: None,
            cluster_admin: false,
        };
        record.set_password(password, &[], vec![7; 16], 2048);
        record
    }

    #[test]
    fn replace_all_drops_missing_principals_so_auth_fails() {
        let store = PrincipalStore::new();
        store.insert(record("gone", "secret"));
        assert!(store.authenticate("gone", "secret").is_some());
        store.replace_all(std::iter::empty());
        assert!(store.authenticate("gone", "secret").is_none());
    }

    #[test]
    fn login_auth_verifies_the_stored_password_and_honours_enabled() {
        let store = PrincipalStore::new();
        store.insert(record("alice", "s3cret"));
        assert!(store.authenticate("alice", "s3cret").is_some());
        assert!(store.authenticate("alice", "wrong").is_none());
        assert!(store.authenticate("missing", "s3cret").is_none());

        let mut disabled = record("bob", "s3cret");
        disabled.enabled = false;
        store.insert(disabled);
        assert!(store.authenticate("bob", "s3cret").is_none());
    }

    #[test]
    fn get_by_id_finds_the_record_independently_of_login() {
        let store = PrincipalStore::new();
        let rec = record("alice", "a");
        let id = rec.id;
        store.insert(rec);
        assert_eq!(store.get_by_id(id).map(|r| r.login.as_str().to_string()), Some("alice".into()));
        assert!(store.get_by_id(Uuid::new_v4()).is_none());
    }

    #[test]
    fn list_and_remove_expose_the_same_records() {
        let store = PrincipalStore::new();
        store.insert(record("alice", "a"));
        store.insert(record("bob", "b"));
        assert_eq!(store.list().len(), 2);
        assert!(store.remove("alice").is_some());
        assert!(store.get("alice").is_none());
        assert_eq!(store.list().len(), 1);
    }
}
