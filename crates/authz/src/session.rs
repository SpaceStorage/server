//! Admin sessions (014).
//!
//! Random tokens stay in [`SessionTokenStore`] for this process. When a master
//! key is installed, login mints an HMAC bearer (`ss1.<hex payload>.<hex mac>`)
//! that any process with the same key can validate. The store is then only a
//! local cache and revocation set.
//!
//! Signed payload (version byte `1`, then big-endian fields):
//! `principal_id` (16) || `cluster_admin` (1) || `generation` (u64) ||
//! `expiry_unix` (u64) || `login` (u16 length + bytes) || `namespace_scopes`
//! (u16 count, each u16 length + bytes) || `csrf` (u16 length + bytes).
//! MAC is HMAC-SHA256 over those payload bytes.

use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

type HmacSha256 = Hmac<Sha256>;

use crate::error::AuthzError;
use crate::principal::PrincipalId;

#[derive(Debug, Clone)]
pub struct Session {
    pub principal_id: PrincipalId,
    pub namespace_id: Option<Uuid>,
    pub credential_generation: u64,
    pub protocol: String,
}

impl Session {
    /// Later-request re-check seam (full logic in US1 T030).
    pub fn recheck(&self, enabled: bool, current_generation: u64) -> Result<(), AuthzError> {
        if !enabled {
            return Err(AuthzError::PrincipalDisabled);
        }
        if current_generation != self.credential_generation {
            return Err(AuthzError::AuthGenerationMismatch);
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct SessionToken {
    pub token_hash: [u8; 32],
    pub principal_id: PrincipalId,
    pub generation: u64,
    pub login: String,
    pub cluster_admin: bool,
    /// 32 random bytes, hex-encoded; not the session secret (018 session-cookie).
    pub csrf_token: String,
    /// Namespace names this session may administer when not `cluster_admin`.
    pub namespace_scopes: Vec<String>,
    pub expires_at: Instant,
}

/// Local session cache. HMAC bearers do not need this map on a survivor.
#[derive(Debug, Default)]
pub struct SessionTokenStore {
    by_hash: HashMap<[u8; 32], SessionToken>,
    revoked: HashSet<[u8; 32]>,
    hmac_key: Option<HmacKey>,
    hmac_key_loaded: bool,
}

/// Master-key bytes. Debug redacts the material.
#[derive(Clone)]
struct HmacKey(Vec<u8>);

impl std::fmt::Debug for HmacKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("hmac-key")
    }
}

impl HmacKey {
    fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl SessionTokenStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn hmac_key_loaded(&self) -> bool {
        self.hmac_key_loaded
    }

    /// Install master-key bytes used to mint and check `ss1` bearers.
    pub fn set_hmac_key(&mut self, key: impl Into<Vec<u8>>) {
        let key = key.into();
        self.hmac_key_loaded = true;
        if key.is_empty() {
            self.hmac_key = None;
        } else {
            self.hmac_key = Some(HmacKey(key));
        }
    }

    /// No master key on this process; keep minting process-local random tokens.
    pub fn mark_hmac_key_absent(&mut self) {
        self.hmac_key_loaded = true;
        self.hmac_key = None;
    }

    pub fn hash_token(secret: &[u8]) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(secret);
        h.finalize().into()
    }

    /// Issue a random 32-byte token; stores SHA-256; returns (hex_token, record).
    pub fn issue(
        &mut self,
        principal_id: PrincipalId,
        login: impl Into<String>,
        cluster_admin: bool,
        generation: u64,
        ttl: Duration,
    ) -> (String, SessionToken) {
        let mut raw = [0u8; 32];
        getrandom_fill(&mut raw);
        let hex = hex_encode(&raw);
        let token_hash = Self::hash_token(&raw);
        let mut csrf_raw = [0u8; 32];
        getrandom_fill(&mut csrf_raw);
        let csrf_token = hex_encode(&csrf_raw);
        let rec = SessionToken {
            token_hash,
            principal_id,
            generation,
            login: login.into(),
            cluster_admin,
            csrf_token,
            namespace_scopes: Vec::new(),
            expires_at: Instant::now() + ttl,
        };
        self.by_hash.insert(token_hash, rec.clone());
        (hex, rec)
    }

    /// Mint an HMAC bearer and cache it. `None` when no key is installed.
    pub fn issue_hmac(
        &mut self,
        principal_id: PrincipalId,
        login: impl Into<String>,
        cluster_admin: bool,
        namespace_scopes: Vec<String>,
        generation: u64,
        ttl: Duration,
    ) -> Option<(String, SessionToken)> {
        let key = self.hmac_key.as_ref()?.as_bytes();
        let now = unix_now();
        let (token, rec) = mint_hmac_session(
            key,
            principal_id,
            &login.into(),
            cluster_admin,
            &namespace_scopes,
            generation,
            ttl,
            now,
        )?;
        self.by_hash.insert(rec.token_hash, rec.clone());
        Some((token, rec))
    }

    /// Resolve a bearer. `ss1.` tokens are checked with the HMAC key alone.
    pub fn resolve(&self, presented: &str) -> Option<SessionToken> {
        let presented = presented.trim();
        if presented.is_empty() {
            return None;
        }
        if presented.starts_with("ss1.") {
            let key = self.hmac_key.as_ref()?.as_bytes();
            let rec = validate_hmac_session(key, presented, unix_now())?;
            if self.revoked.contains(&rec.token_hash) {
                return None;
            }
            return Some(rec);
        }
        let hash = if let Ok(bytes) = hex_decode(presented) {
            if bytes.len() == 32 {
                Self::hash_token(&bytes)
            } else {
                Self::hash_token(presented.as_bytes())
            }
        } else {
            Self::hash_token(presented.as_bytes())
        };
        let rec = self.by_hash.get(&hash)?.clone();
        if Instant::now() >= rec.expires_at {
            return None;
        }
        Some(rec)
    }

    pub fn revoke_hash(&mut self, hash: &[u8; 32]) {
        self.by_hash.remove(hash);
        self.revoked.insert(*hash);
    }

    pub fn set_namespace_scopes(&mut self, hash: &[u8; 32], scopes: Vec<String>) {
        if let Some(rec) = self.by_hash.get_mut(hash) {
            rec.namespace_scopes = scopes;
        }
    }

    /// Resolve from `ss_session` cookie hex (same as bearer hex rules).
    pub fn resolve_cookie(&self, cookie_hex: &str) -> Option<SessionToken> {
        self.resolve(cookie_hex)
    }
}

/// Constant-time compare for CSRF proofs.
pub fn csrf_tokens_equal(expected: &str, presented: &str) -> bool {
    use subtle::ConstantTimeEq;
    let a = expected.as_bytes();
    let b = presented.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    a.ct_eq(b).into()
}

/// Mint `ss1.<hex payload>.<hex mac>` without a [`SessionTokenStore`].
///
/// `now_unix` is the clock used for `expiry = now_unix + ttl`. Returns `None`
/// when `key` is empty or a length does not fit in `u16`.
pub fn mint_hmac_session(
    key: &[u8],
    principal_id: PrincipalId,
    login: &str,
    cluster_admin: bool,
    namespace_scopes: &[String],
    generation: u64,
    ttl: Duration,
    now_unix: u64,
) -> Option<(String, SessionToken)> {
    if key.is_empty() {
        return None;
    }
    let mut csrf_raw = [0u8; 32];
    getrandom_fill(&mut csrf_raw);
    let csrf_token = hex_encode(&csrf_raw);
    let expiry = now_unix.saturating_add(ttl.as_secs());
    let payload = encode_hmac_payload(
        principal_id,
        cluster_admin,
        generation,
        expiry,
        login,
        namespace_scopes,
        &csrf_token,
    )?;
    let mac = hmac_sha256(key, &payload)?;
    let token = format!("ss1.{}.{}", hex_encode(&payload), hex_encode(&mac));
    let token_hash = SessionTokenStore::hash_token(token.as_bytes());
    let remaining = expiry.saturating_sub(now_unix).max(1);
    let rec = SessionToken {
        token_hash,
        principal_id,
        generation,
        login: login.to_string(),
        cluster_admin,
        csrf_token,
        namespace_scopes: namespace_scopes.to_vec(),
        expires_at: Instant::now() + Duration::from_secs(remaining),
    };
    Some((token, rec))
}

/// Recompute HMAC and parse claims. `None` after `expiry_unix` or with the wrong key.
/// Does not consult a [`SessionTokenStore`].
pub fn validate_hmac_session(key: &[u8], token: &str, now_unix: u64) -> Option<SessionToken> {
    if key.is_empty() {
        return None;
    }
    let token = token.trim();
    let mut parts = token.split('.');
    let ver = parts.next()?;
    let payload_hex = parts.next()?;
    let mac_hex = parts.next()?;
    if parts.next().is_some() || ver != "ss1" {
        return None;
    }
    let payload = hex_decode(payload_hex).ok()?;
    let mac = hex_decode(mac_hex).ok()?;
    if mac.len() != 32 {
        return None;
    }
    verify_hmac(key, &payload, &mac)?;
    let claims = decode_hmac_payload(&payload)?;
    if now_unix >= claims.expiry_unix {
        return None;
    }
    let remaining = claims.expiry_unix.saturating_sub(now_unix).max(1);
    Some(SessionToken {
        token_hash: SessionTokenStore::hash_token(token.as_bytes()),
        principal_id: claims.principal_id,
        generation: claims.generation,
        login: claims.login,
        cluster_admin: claims.cluster_admin,
        csrf_token: claims.csrf_token,
        namespace_scopes: claims.namespace_scopes,
        expires_at: Instant::now() + Duration::from_secs(remaining),
    })
}

struct HmacClaims {
    principal_id: PrincipalId,
    cluster_admin: bool,
    generation: u64,
    expiry_unix: u64,
    login: String,
    namespace_scopes: Vec<String>,
    csrf_token: String,
}

fn encode_hmac_payload(
    principal_id: PrincipalId,
    cluster_admin: bool,
    generation: u64,
    expiry_unix: u64,
    login: &str,
    namespace_scopes: &[String],
    csrf_token: &str,
) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(64 + login.len() + csrf_token.len());
    out.push(1);
    out.extend_from_slice(principal_id.as_bytes());
    out.push(u8::from(cluster_admin));
    out.extend_from_slice(&generation.to_be_bytes());
    out.extend_from_slice(&expiry_unix.to_be_bytes());
    push_str(&mut out, login)?;
    let count = u16::try_from(namespace_scopes.len()).ok()?;
    out.extend_from_slice(&count.to_be_bytes());
    for scope in namespace_scopes {
        push_str(&mut out, scope)?;
    }
    push_str(&mut out, csrf_token)?;
    Some(out)
}

fn decode_hmac_payload(mut buf: &[u8]) -> Option<HmacClaims> {
    if buf.first().copied()? != 1 {
        return None;
    }
    buf = &buf[1..];
    let principal_id = PrincipalId::from_bytes(take_array::<16>(&mut buf)?);
    let cluster_admin = match take_u8(&mut buf)? {
        0 => false,
        1 => true,
        _ => return None,
    };
    let generation = u64::from_be_bytes(take_array(&mut buf)?);
    let expiry_unix = u64::from_be_bytes(take_array(&mut buf)?);
    let login = take_str(&mut buf)?;
    let count = u16::from_be_bytes(take_array(&mut buf)?);
    let mut namespace_scopes = Vec::with_capacity(count as usize);
    for _ in 0..count {
        namespace_scopes.push(take_str(&mut buf)?);
    }
    let csrf_token = take_str(&mut buf)?;
    if !buf.is_empty() {
        return None;
    }
    Some(HmacClaims {
        principal_id,
        cluster_admin,
        generation,
        expiry_unix,
        login,
        namespace_scopes,
        csrf_token,
    })
}

fn push_str(out: &mut Vec<u8>, s: &str) -> Option<()> {
    let len = u16::try_from(s.len()).ok()?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(s.as_bytes());
    Some(())
}

fn take_u8(buf: &mut &[u8]) -> Option<u8> {
    let (first, rest) = buf.split_first()?;
    *buf = rest;
    Some(*first)
}

fn take_array<const N: usize>(buf: &mut &[u8]) -> Option<[u8; N]> {
    if buf.len() < N {
        return None;
    }
    let mut arr = [0u8; N];
    arr.copy_from_slice(&buf[..N]);
    *buf = &buf[N..];
    Some(arr)
}

fn take_str(buf: &mut &[u8]) -> Option<String> {
    let len = u16::from_be_bytes(take_array(buf)?) as usize;
    if buf.len() < len {
        return None;
    }
    let s = std::str::from_utf8(&buf[..len]).ok()?.to_string();
    *buf = &buf[len..];
    Some(s)
}

fn hmac_sha256(key: &[u8], payload: &[u8]) -> Option<[u8; 32]> {
    let mut mac = HmacSha256::new_from_slice(key).ok()?;
    mac.update(payload);
    let bytes = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Some(out)
}

fn verify_hmac(key: &[u8], payload: &[u8], mac_bytes: &[u8]) -> Option<()> {
    let mut mac = HmacSha256::new_from_slice(key).ok()?;
    mac.update(payload);
    mac.verify_slice(mac_bytes).ok()
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn getrandom_fill(buf: &mut [u8]) {
    getrandom::getrandom(buf).expect("session token entropy");
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xf) as usize] as char);
    }
    out
}

fn hex_decode(s: &str) -> Result<Vec<u8>, ()> {
    if s.len() % 2 != 0 {
        return Err(());
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let hi = from_hex(bytes[i])?;
        let lo = from_hex(bytes[i + 1])?;
        out.push((hi << 4) | lo);
        i += 2;
    }
    Ok(out)
}

fn from_hex(b: u8) -> Result<u8, ()> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue_and_resolve() {
        let mut store = SessionTokenStore::new();
        let pid = Uuid::now_v7();
        let (tok, _) = store.issue(pid, "admin", true, 1, Duration::from_secs(3600));
        let rec = store.resolve(&tok).expect("resolve");
        assert_eq!(rec.principal_id, pid);
        assert!(rec.cluster_admin);
        assert!(store.resolve("nope").is_none());
    }

    #[test]
    fn hmac_session_validates_without_store_and_rejects_expiry_or_wrong_key() {
        let key = b"cluster-master-key-material!!";
        let wrong = b"other-master-key-material!!!!";
        let pid = Uuid::from_u128(0x1111_2222_3333_4444);
        let now = unix_now();
        let scopes = vec!["acme".to_string()];
        let (token, minted) = mint_hmac_session(
            key,
            pid,
            "admin",
            true,
            &scopes,
            7,
            Duration::from_secs(60),
            now,
        )
        .expect("mint");
        let rec = validate_hmac_session(key, &token, now).expect("same key");
        assert_eq!(rec.principal_id, pid);
        assert!(rec.cluster_admin);
        assert_eq!(rec.generation, 7);
        assert_eq!(rec.login, "admin");
        assert_eq!(rec.namespace_scopes, scopes);
        assert_eq!(rec.csrf_token, minted.csrf_token);
        assert!(validate_hmac_session(key, &token, now + 60).is_none());
        assert!(validate_hmac_session(wrong, &token, now).is_none());

        let mut survivor = SessionTokenStore::new();
        survivor.set_hmac_key(key.to_vec());
        let from_store = survivor
            .resolve(&token)
            .expect("survivor without issuer cache");
        assert_eq!(from_store.principal_id, pid);
        assert_eq!(from_store.namespace_scopes, scopes);
    }

    #[test]
    fn hmac_resolve_honours_projected_revocation_hash() {
        let key = b"cluster-master-key-material!!";
        let pid = Uuid::from_u128(99);
        let now = unix_now();
        let (token, minted) = mint_hmac_session(
            key,
            pid,
            "admin",
            true,
            &[],
            1,
            Duration::from_secs(600),
            now,
        )
        .expect("mint");
        let mut store = SessionTokenStore::new();
        store.set_hmac_key(key.to_vec());
        assert!(store.resolve(&token).is_some());
        store.revoke_hash(&minted.token_hash);
        assert!(store.resolve(&token).is_none());
    }
}
