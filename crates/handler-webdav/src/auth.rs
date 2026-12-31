//! Basic + Digest (RFC 2617 MD5, `qop=auth`) authentication over the shared
//! `014` namespace-bound credential store (022 T014/T045; contracts/auth.md).
//!
//! No protocol-private credential store: the presented Basic password is checked
//! against the principal's [`BasicVerifier`] and Digest against the principal's
//! per-realm HA1, both carried on the same `014` record. A credential with no
//! namespace binding is refused at authentication (`401`, no session, no data
//! access) (FR-006/FR-010/FR-070/FR-071; R5).

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use md5::{Digest, Md5};
use spacestorage_authz::{BasicVerifier, DigestHa1ByRealm, PrincipalStore, Verb};
use uuid::Uuid;

/// Demo credential login/password (Suite A fixtures; not a realm literal).
pub const DEMO_USER: &str = "demo";
pub const DEMO_PASS: &str = "demo";

/// Fixed PBKDF2 salt for the built-in demo credential (tests/demo only).
const DEMO_SALT: &[u8] = b"spacestorage-webdav-demo-salt";
const DEMO_ITERATIONS: u32 = 4096;

pub fn md5_hex(data: &str) -> String {
    let digest = Md5::digest(data.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Expected `response` digest for `qop=auth` (RFC 2617).
pub fn digest_response(
    username: &str,
    password: &str,
    realm: &str,
    method: &str,
    uri: &str,
    nonce: &str,
    nc: &str,
    cnonce: &str,
    qop: &str,
) -> String {
    let ha1 = md5_hex(&format!("{username}:{realm}:{password}"));
    let ha2 = md5_hex(&format!("{method}:{uri}"));
    if qop == "auth" || qop == "auth-int" {
        md5_hex(&format!("{ha1}:{nonce}:{nc}:{cnonce}:{qop}:{ha2}"))
    } else {
        md5_hex(&format!("{ha1}:{nonce}:{ha2}"))
    }
}

// --- credential store (`014`) ----------------------------------------------

/// A namespace-bound WebDAV credential resolved from the shared `014` store.
#[derive(Debug, Clone)]
pub struct WebDavCredential {
    pub login: String,
    /// `None` = unbound principal, refused at authentication (FR-006/FR-071).
    pub namespace: Option<String>,
    /// Closed-vocabulary grants (`Verb::bits`).
    pub grants: u16,
    pub basic: BasicVerifier,
    pub digest_ha1: DigestHa1ByRealm,
}

impl WebDavCredential {
    /// Provision a credential for `login` with `password`, deriving both the
    /// Basic verifier and the per-realm Digest HA1 (the `014` bootstrap path).
    pub fn new(
        login: impl Into<String>,
        password: &str,
        namespace: Option<String>,
        grants: Verb,
        realms: &[&str],
    ) -> Self {
        let login = login.into();
        let mut digest_ha1 = DigestHa1ByRealm::default();
        for realm in realms {
            digest_ha1.insert(&login, realm, password);
        }
        Self {
            login,
            namespace,
            grants: grants.bits(),
            basic: BasicVerifier::derive(password, DEMO_SALT.to_vec(), DEMO_ITERATIONS),
            digest_ha1,
        }
    }
}

/// Lookup facade over the `014` principal store. Production resolves principals
/// here; Suite A registers the demo + isolation credentials.
#[derive(Debug, Default)]
pub struct WebDavCredentialStore {
    by_login: RwLock<HashMap<String, WebDavCredential>>,
}

impl WebDavCredentialStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// The built-in `demo`/`demo` credential bound to the `demo` namespace.
    /// Rebuild WebDAV credentials from the shared `014` tenant projection.
    pub fn sync_tenant_principals(
        &self,
        principals: &PrincipalStore,
        namespace_name: impl Fn(Uuid) -> Option<String>,
    ) {
        let mut next = HashMap::new();
        for record in principals.list() {
            if !record.enabled || record.cluster_admin {
                continue;
            }
            let Some(ns_id) = record.namespace_binding else {
                continue;
            };
            let Some(namespace) = namespace_name(ns_id) else {
                continue;
            };
            let Some(basic) = record.basic.clone() else {
                continue;
            };
            let cred = WebDavCredential {
                login: record.login.as_str().to_string(),
                namespace: Some(namespace),
                grants: Verb::IMPLICIT_TENANT.bits(),
                basic,
                digest_ha1: record.digest_ha1.clone(),
            };
            next.insert(record.login.as_str().to_string(), cred);
        }
        *self.by_login.write().unwrap() = next;
    }

    pub fn with_demo_default() -> Arc<Self> {
        let store = Self::new();
        store.insert(WebDavCredential::new(
            DEMO_USER,
            DEMO_PASS,
            Some("demo".into()),
            Verb::IMPLICIT_TENANT,
            &["SpaceStorage"],
        ));
        Arc::new(store)
    }

    pub fn insert(&self, cred: WebDavCredential) {
        self.by_login
            .write()
            .expect("credential store")
            .insert(cred.login.clone(), cred);
    }

    pub fn lookup(&self, login: &str) -> Option<WebDavCredential> {
        self.by_login.read().expect("credential store").get(login).cloned()
    }
}

// --- outcomes ---------------------------------------------------------------

/// Why authentication did not produce a session (T045/T048).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    /// Missing/invalid credentials: answer `401` with both challenges.
    Unauthorized,
    /// A documented-but-unimplemented capability (e.g. Digest `qop=auth-int`):
    /// answer `501` naming the capability, never a silent success (T048).
    NotYetImplemented(&'static str),
}

/// The result of a successful authentication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthOutcome {
    pub login: String,
    pub namespace: Option<String>,
    /// False for an unbound/forced-unbound principal (refused before data).
    pub namespace_bound: bool,
    pub grants: u16,
    /// The presented Digest `nc` (hex counter), for per-connection replay
    /// protection (T045). `None` for Basic/demo auth.
    pub digest_nc: Option<u64>,
}

fn auth_outcome(login: String, cred: &WebDavCredential, force_unbound: bool) -> AuthOutcome {
    AuthOutcome {
        login,
        namespace: if force_unbound { None } else { cred.namespace.clone() },
        namespace_bound: cred.namespace.is_some() && !force_unbound,
        grants: cred.grants,
        digest_nc: None,
    }
}

/// Authenticate a WebDAV request against `store`. `x-spacestorage-demo-auth`
/// resolves the login key (Suite A only); `x-spacestorage-unbound-test: 1`
/// forces a namespace-less principal (US5 sc.1).
fn demo_auth_enabled(allow_runtime: bool) -> bool {
    #[cfg(test)]
    {
        let _ = allow_runtime;
        true
    }
    #[cfg(not(test))]
    {
        allow_runtime && cfg!(feature = "suite-a-demo-auth")
    }
}

pub fn authenticate(
    method: &str,
    headers: &[(String, String)],
    store: &WebDavCredentialStore,
    realm: &str,
    digest_nonce: &str,
    allow_demo_auth: bool,
) -> Result<AuthOutcome, AuthError> {
    let force_unbound = header(headers, "x-spacestorage-unbound-test") == Some("1");

    if let Some(login) = header(headers, "x-spacestorage-demo-auth") {
        if !demo_auth_enabled(allow_demo_auth) {
            return Err(AuthError::Unauthorized);
        }
        let cred = store.lookup(login).ok_or(AuthError::Unauthorized)?;
        return Ok(auth_outcome(login.to_string(), &cred, force_unbound));
    }

    let authorization = header(headers, "authorization")
        .ok_or(AuthError::Unauthorized)?
        .trim();
    if let Some(b64) = authorization.strip_prefix("Basic ") {
        let (login, password) = decode_basic(b64.trim()).ok_or(AuthError::Unauthorized)?;
        let cred = store.lookup(&login).ok_or(AuthError::Unauthorized)?;
        if !cred.basic.verify(&password) {
            return Err(AuthError::Unauthorized);
        }
        return Ok(auth_outcome(login, &cred, force_unbound));
    }
    if let Some(rest) = authorization.strip_prefix("Digest ") {
        let params = parse_auth_params(rest);
        // `qop=auth-int` is a documented Not-yet-implemented placeholder (T048).
        if params.get("qop").map(String::as_str) == Some("auth-int") {
            return Err(AuthError::NotYetImplemented("digest-qop-auth-int"));
        }
        let login = params
            .get("username")
            .cloned()
            .ok_or(AuthError::Unauthorized)?;
        let cred = store.lookup(&login).ok_or(AuthError::Unauthorized)?;
        if !verify_digest(&params, method, realm, digest_nonce, &cred) {
            return Err(AuthError::Unauthorized);
        }
        let mut outcome = auth_outcome(login, &cred, force_unbound);
        outcome.digest_nc = params
            .get("nc")
            .and_then(|nc| u64::from_str_radix(nc.trim(), 16).ok());
        return Ok(outcome);
    }
    Err(AuthError::Unauthorized)
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// Verify a presented Digest `response` against the principal's per-realm HA1.
fn verify_digest(
    params: &HashMap<String, String>,
    method: &str,
    realm: &str,
    expected_nonce: &str,
    cred: &WebDavCredential,
) -> bool {
    if params.get("realm").map(String::as_str) != Some(realm) {
        return false;
    }
    let Some(nonce) = params.get("nonce") else {
        return false;
    };
    if nonce != expected_nonce {
        return false;
    }
    if let Some(alg) = params.get("algorithm") {
        if !alg.eq_ignore_ascii_case("MD5") {
            return false;
        }
    }
    let Some(ha1) = cred.digest_ha1.ha1_for(realm) else {
        return false;
    };
    let Some(response) = params.get("response") else {
        return false;
    };
    let digest_uri = params.get("uri").map(String::as_str).unwrap_or("");
    let qop = params.get("qop").map(String::as_str).unwrap_or("");
    let nc = params.get("nc").map(String::as_str).unwrap_or("");
    let cnonce = params.get("cnonce").map(String::as_str).unwrap_or("");

    let ha2 = md5_hex(&format!("{method}:{digest_uri}"));
    let expected = if qop == "auth" {
        if nc.is_empty() || cnonce.is_empty() {
            return false;
        }
        md5_hex(&format!("{ha1}:{nonce}:{nc}:{cnonce}:auth:{ha2}"))
    } else if qop.is_empty() {
        md5_hex(&format!("{ha1}:{nonce}:{ha2}"))
    } else {
        // `qop=auth-int` is Not yet implemented (T048).
        return false;
    };
    constant_time_eq(response.as_bytes(), expected.as_bytes())
}

// --- challenges -------------------------------------------------------------

pub fn basic_challenge(realm: &str) -> String {
    format!(r#"Basic realm="{realm}""#)
}

pub fn digest_challenge(realm: &str, nonce: &str) -> String {
    format!(r#"Digest realm="{realm}", nonce="{nonce}", algorithm=MD5, qop="auth""#)
}

pub fn unauthorized_response_body() -> &'static str {
    "authentication required"
}

/// The `401` challenge carrying **both** `WWW-Authenticate` schemes (FR-070).
/// Kept alive (`Connection: keep-alive`) so a Digest client can answer on the
/// same connection. `head` suppresses the message body for a `HEAD` request
/// while keeping the `Content-Length` a `GET` would return (RFC 7231 §4.3.2).
pub fn unauthorized_http(realm: &str, nonce: &str, head: bool) -> String {
    let body = unauthorized_response_body();
    let tail = if head { "" } else { body };
    format!(
        "HTTP/1.1 401 Unauthorized\r\n\
         WWW-Authenticate: {}\r\n\
         WWW-Authenticate: {}\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         X-SpaceStorage-Error: auth_required\r\n\
         Content-Length: {}\r\n\
         \r\n\
         {tail}",
        basic_challenge(realm),
        digest_challenge(realm, nonce),
        body.len()
    )
}

pub fn new_nonce() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    md5_hex(&format!("nonce:{t}"))
}

// --- helpers ----------------------------------------------------------------

fn decode_basic(b64: &str) -> Option<(String, String)> {
    let decoded = base64_decode(b64)?;
    let s = String::from_utf8(decoded).ok()?;
    let (u, p) = s.split_once(':')?;
    Some((u.to_string(), p.to_string()))
}

fn parse_auth_params(s: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut i = 0;
    let bytes = s.as_bytes();
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b',') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        while i < bytes.len() && bytes[i] != b'=' {
            i += 1;
        }
        let key = s[start..i].trim().to_ascii_lowercase();
        if i >= bytes.len() || bytes[i] != b'=' {
            break;
        }
        i += 1;
        let val = if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            let vstart = i;
            while i < bytes.len() && bytes[i] != b'"' {
                i += 1;
            }
            let v = s[vstart..i].to_string();
            if i < bytes.len() {
                i += 1;
            }
            v
        } else {
            let vstart = i;
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            s[vstart..i].trim().to_string()
        };
        out.insert(key, val);
    }
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn base64_decode(input: &str) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::new();
    let mut buf = 0u32;
    let mut bits = 0u32;
    for &b in input.as_bytes() {
        if b == b'=' {
            break;
        }
        let Some(v) = val(b) else {
            continue;
        };
        buf = (buf << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
            buf &= (1 << bits) - 1;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> Arc<WebDavCredentialStore> {
        WebDavCredentialStore::with_demo_default()
    }

    fn basic_header(user: &str, pass: &str) -> String {
        let table = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let input = format!("{user}:{pass}");
        let bytes = input.as_bytes();
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = *chunk.get(1).unwrap_or(&0) as u32;
            let b2 = *chunk.get(2).unwrap_or(&0) as u32;
            let n = (b0 << 16) | (b1 << 8) | b2;
            let t = table.as_bytes();
            out.push(t[((n >> 18) & 0x3f) as usize] as char);
            out.push(t[((n >> 12) & 0x3f) as usize] as char);
            out.push(if chunk.len() > 1 { t[((n >> 6) & 0x3f) as usize] as char } else { '=' });
            out.push(if chunk.len() > 2 { t[(n & 0x3f) as usize] as char } else { '=' });
        }
        out
    }

    #[test]
    fn basic_demo_credentials() {
        let s = store();
        let h = vec![("authorization".to_string(), format!("Basic {}", basic_header(DEMO_USER, DEMO_PASS)))];
        let ok = authenticate("GET", &h, &s, "SpaceStorage", "n", false).unwrap();
        assert_eq!(ok.login, DEMO_USER);
        assert_eq!(ok.namespace.as_deref(), Some("demo"));
        assert!(ok.namespace_bound);

        let bad = vec![("authorization".to_string(), format!("Basic {}", basic_header(DEMO_USER, "wrong")))];
        assert!(authenticate("GET", &bad, &s, "SpaceStorage", "n", false).is_err());
    }

    #[test]
    fn digest_roundtrip_against_per_realm_ha1() {
        let s = store();
        let nonce = "test-nonce";
        let response = digest_response(DEMO_USER, DEMO_PASS, "SpaceStorage", "GET", "/x", nonce, "00000001", "c1", "auth");
        let h = vec![(
            "authorization".to_string(),
            format!(r#"Digest username="{DEMO_USER}", realm="SpaceStorage", nonce="{nonce}", uri="/x", response="{response}", qop=auth, nc=00000001, cnonce="c1""#),
        )];
        let out = authenticate("GET", &h, &s, "SpaceStorage", nonce, false).unwrap();
        assert_eq!(out.digest_nc, Some(1), "nc is carried in hex for replay guard");
        // A realm the principal was not provisioned for fails.
        assert!(authenticate("GET", &h, &s, "OtherRealm", nonce, false).is_err());
    }

    #[test]
    fn unbound_marker_forces_a_namespace_less_principal() {
        let s = store();
        let h = vec![
            ("x-spacestorage-demo-auth".to_string(), DEMO_USER.to_string()),
            ("x-spacestorage-unbound-test".to_string(), "1".to_string()),
        ];
        let out = authenticate("GET", &h, &s, "SpaceStorage", "n", false).unwrap();
        assert!(!out.namespace_bound);
        assert!(out.namespace.is_none());
    }

    #[test]
    fn missing_credentials_are_refused() {
        let s = store();
        assert!(authenticate("GET", &[], &s, "SpaceStorage", "n", false).is_err());
    }

    #[test]
    fn unauthorized_offers_both_schemes_with_realm() {
        let msg = unauthorized_http("SpaceStorage", "n1", false);
        assert!(msg.contains(r#"WWW-Authenticate: Basic realm="SpaceStorage""#));
        assert!(msg.contains(r#"WWW-Authenticate: Digest realm="SpaceStorage", nonce="n1""#));
        assert!(msg.contains("401 Unauthorized"));
        assert!(!msg.contains("Connection: close"), "keep-alive so Digest can reuse the connection");
    }
}
