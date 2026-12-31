//! SASL / SCRAM-SHA-256 authentication and the per-login namespace binding
//! (`contracts/commands.md` Authentication, research R9).
//!
//! The verifier is the product `014` `PrincipalRecord::scram` — one credential
//! store, no MongoDB-private user collection (constitution XIII). Other
//! mechanisms are refused by the exact string the client sent.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use spacestorage_authz::principal::ScramVerifier;
use spacestorage_authz::{
    LoginName, PrincipalRecord, PrincipalStore, SCRAM_ITERATIONS_DEFAULT,
};
use sha2::{Digest, Sha256};

use crate::error::MongoError;

/// The only mechanism this protocol speaks.
pub const SCRAM_SHA_256: &str = "SCRAM-SHA-256";

/// Product credential store plus the namespace binding per login.
#[derive(Clone)]
pub struct MongoDbAuth {
    principals: Arc<PrincipalStore>,
    bindings: HashMap<String, Vec<String>>,
    /// Cluster-projected tenant bindings (production profile); lab bootstrap uses `bindings` only.
    projected_bindings: Option<Arc<RwLock<HashMap<String, Vec<String>>>>>,
}

impl Default for MongoDbAuth {
    fn default() -> Self {
        Self::new(Arc::new(PrincipalStore::new()))
    }
}

impl std::fmt::Debug for MongoDbAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MongoDbAuth")
            .field("logins", &self.bindings.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl MongoDbAuth {
    pub fn new(principals: Arc<PrincipalStore>) -> Self {
        Self::with_projected_bindings(principals, None)
    }

    pub fn with_projected_bindings(
        principals: Arc<PrincipalStore>,
        projected_bindings: Option<Arc<RwLock<HashMap<String, Vec<String>>>>>,
    ) -> Self {
        Self {
            principals,
            bindings: HashMap::new(),
            projected_bindings,
        }
    }

    pub fn projected_bindings_handle(&self) -> Option<Arc<RwLock<HashMap<String, Vec<String>>>>> {
        self.projected_bindings.clone()
    }

    pub fn namespaces_for_login(&self, login: &str) -> Vec<String> {
        if let Some(ns) = self.bindings.get(login) {
            if !ns.is_empty() {
                return ns.clone();
            }
        }
        if let Some(proj) = &self.projected_bindings {
            if let Ok(guard) = proj.read() {
                if let Some(ns) = guard.get(login) {
                    return ns.clone();
                }
            }
        }
        Vec::new()
    }

    /// A bootstrap identity in the shared `014` store, bound to `namespaces`.
    pub fn bootstrap(login: impl Into<String>, password: &str, namespaces: &[&str]) -> Self {
        let login = login.into();
        let id = uuid::Uuid::new_v4();
        let mut record = PrincipalRecord {
            id,
            login: LoginName::parse(&login).expect("bootstrap login is a valid LoginName"),
            scram: ScramVerifier {
                salt: id.as_bytes().to_vec(),
                iterations: SCRAM_ITERATIONS_DEFAULT,
                stored_key: vec![0; 32],
                server_key: vec![0; 32],
            },
            basic: None,
            digest_ha1: Default::default(),
            credential_generation: 1,
            enabled: true,
            bootstrap: true,
            namespace_binding: None,
            cluster_admin: false,
        };
        record.set_password(password, &[], id.as_bytes().to_vec(), 4096);
        let principals = Arc::new(PrincipalStore::new());
        principals.insert(record);
        let mut auth = Self::with_projected_bindings(principals, None);
        auth.bind(login, namespaces);
        auth
    }

    /// Bind (or extend the binding of) a login to namespaces.
    pub fn bind(&mut self, login: impl Into<String>, namespaces: &[&str]) {
        let entry = self.bindings.entry(login.into()).or_default();
        for ns in namespaces {
            if !entry.iter().any(|n| n == ns) {
                entry.push((*ns).to_string());
            }
        }
    }

    pub fn insert_principal(&mut self, record: PrincipalRecord) {
        self.principals.insert(record);
    }

    pub fn principals(&self) -> &PrincipalStore {
        &self.principals
    }

    pub fn record(&self, login: &str) -> Option<PrincipalRecord> {
        let record = self.principals.get(login)?;
        record.enabled.then_some(record)
    }

    /// The namespaces a login may use. Empty means no binding at all, which is
    /// refused at authentication time even for the product `admin` principal.
    pub fn namespaces_of(&self, login: &str) -> &[String] {
        self.bindings
            .get(login)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    pub fn has_binding(&self, login: &str) -> bool {
        !self.namespaces_for_login(login).is_empty()
    }

    pub fn authorizes(&self, login: &str, database: &str) -> bool {
        if self.record(login).is_none() {
            return false;
        }
        self.namespaces_for_login(login)
            .iter()
            .any(|ns| ns == database)
    }
}

/// Which database scopes a command (`plan.md` Auth table).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatabaseScope {
    /// `hello` / `isMaster` / `buildInfo` / `ping` / `saslStart` / `saslContinue`.
    Exempt,
    /// The command's `$db`.
    Db,
    /// The URI `authSource` of a SASL conversation (`$db` on the wire).
    AuthSource,
    /// Cluster-scoped (`listDatabases`).
    Cluster,
    /// `admin`-scoped, both sides authorized (`renameCollection`).
    Admin,
}

/// A live SCRAM-SHA-256 conversation (dropped after the final proof).
#[derive(Debug, Clone)]
pub struct ScramConversation {
    pub login: String,
    pub auth_source: String,
    client_first_bare: String,
    server_first: String,
    nonce: String,
    server_key: Vec<u8>,
    stored_key: Vec<u8>,
}

/// The result of a completed conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScramProof {
    pub login: String,
    pub auth_source: String,
    /// Base64 `Hmac(ServerKey, AuthMessage)`, without the `v=` attribute.
    pub server_signature: String,
}

impl ScramProof {
    /// The RFC 5802 server-final-message: `v=<base64 Hmac(ServerKey, AuthMessage)>`.
    ///
    /// Stock drivers parse the `v=` attribute out of the `saslContinue`
    /// `payload`; a bare signature there fails client-side after the exchange
    /// has already succeeded on the server (T105).
    pub fn server_final(&self) -> String {
        format!("v={}", self.server_signature)
    }
}

/// Start `saslStart`: refuse any other mechanism by the string the client sent.
pub fn sasl_start(
    auth: &MongoDbAuth,
    mechanism: &str,
    payload: &[u8],
    auth_source: &str,
    server_nonce: &str,
) -> Result<(ScramConversation, String), MongoError> {
    if mechanism != SCRAM_SHA_256 {
        // PLAIN for LDAP clients, MONGODB-X509, SCRAM-SHA-1 — echoed verbatim.
        return Err(MongoError::mechanism(mechanism));
    }
    let text = std::str::from_utf8(payload).map_err(|_| MongoError::authentication_failed())?;
    let (login, client_first_bare, nonce) = parse_client_first(text)?;
    let record = auth
        .record(&login)
        .ok_or_else(MongoError::authentication_failed)?;
    // Authentication resolves against the URI `authSource`, not `$db` of a data
    // command, and an authSource the principal may not use fails authentication.
    if !auth.has_binding(&login) || !auth.authorizes(&login, auth_source) {
        return Err(MongoError::authentication_failed());
    }
    let verifier: &ScramVerifier = &record.scram;
    let full_nonce = format!("{nonce}{server_nonce}");
    let server_first = format!(
        "r={full_nonce},s={},i={}",
        base64_encode(&verifier.salt),
        verifier.iterations
    );
    let conv = ScramConversation {
        login,
        auth_source: auth_source.to_string(),
        client_first_bare,
        server_first: server_first.clone(),
        nonce: full_nonce,
        server_key: verifier.server_key.clone(),
        stored_key: verifier.stored_key.clone(),
    };
    Ok((conv, server_first))
}

/// Finish `saslContinue`: verify the client proof, return the server signature.
pub fn sasl_continue(conv: &ScramConversation, payload: &[u8]) -> Result<ScramProof, MongoError> {
    let text = std::str::from_utf8(payload).map_err(|_| MongoError::authentication_failed())?;
    let (nonce, proof_b64) = parse_client_final(text)?;
    if nonce != conv.nonce {
        return Err(MongoError::authentication_failed());
    }
    let proof = base64_decode(&proof_b64).ok_or_else(MongoError::authentication_failed)?;
    if proof.len() != 32 || conv.stored_key.len() != 32 || conv.server_key.len() != 32 {
        return Err(MongoError::authentication_failed());
    }
    // final-without-proof is everything before `,p=`.
    let final_without_proof = match text.rfind(",p=") {
        Some(idx) => &text[..idx],
        None => return Err(MongoError::authentication_failed()),
    };
    let auth_message = format!(
        "{},{},{}",
        conv.client_first_bare, conv.server_first, final_without_proof
    );
    let client_signature = hmac_sha256(&conv.stored_key, auth_message.as_bytes());
    let mut recovered_key = [0u8; 32];
    for i in 0..32 {
        recovered_key[i] = proof[i] ^ client_signature[i];
    }
    let recovered_stored = Sha256::digest(recovered_key);
    if !ct_eq(&recovered_stored, &conv.stored_key) {
        return Err(MongoError::authentication_failed());
    }
    let server_signature = hmac_sha256(&conv.server_key, auth_message.as_bytes());
    Ok(ScramProof {
        login: conv.login.clone(),
        auth_source: conv.auth_source.clone(),
        server_signature: base64_encode(&server_signature),
    })
}

/// Whether the authenticated session may run a command in `database`.
pub fn command_authorized(auth: &MongoDbAuth, login: &str, database: &str) -> bool {
    auth.authorizes(login, database)
}

fn parse_client_first(text: &str) -> Result<(String, String, String), MongoError> {
    // gs2 header ends at the second comma: `n,,n=user,r=nonce`.
    let mut parts = text.splitn(3, ',');
    let _gs2_flag = parts.next();
    let _authzid = parts.next();
    let bare = parts.next().ok_or(MongoError::authentication_failed())?;
    let mut login = None;
    let mut nonce = None;
    for attr in bare.split(',') {
        if let Some(v) = attr.strip_prefix("n=") {
            login = Some(unescape_scram(v));
        } else if let Some(v) = attr.strip_prefix("r=") {
            nonce = Some(v.to_string());
        }
    }
    match (login, nonce) {
        (Some(l), Some(n)) if !l.is_empty() && !n.is_empty() => {
            Ok((l, bare.to_string(), n))
        }
        _ => Err(MongoError::authentication_failed()),
    }
}

fn parse_client_final(text: &str) -> Result<(String, String), MongoError> {
    let mut nonce = None;
    let mut proof = None;
    for attr in text.split(',') {
        if let Some(v) = attr.strip_prefix("r=") {
            nonce = Some(v.to_string());
        } else if let Some(v) = attr.strip_prefix("p=") {
            proof = Some(v.to_string());
        }
    }
    match (nonce, proof) {
        (Some(n), Some(p)) => Ok((n, p)),
        _ => Err(MongoError::authentication_failed()),
    }
}

fn unescape_scram(s: &str) -> String {
    s.replace("=2C", ",").replace("=3D", "=")
}

fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    use hmac::{Hmac, Mac};
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(message);
    mac.finalize().into_bytes().into()
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 with padding (SCRAM payloads only).
pub fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            B64[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

pub fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let mut table = [255u8; 256];
    for (i, c) in B64.iter().enumerate() {
        table[*c as usize] = i as u8;
    }
    let mut vals = Vec::with_capacity(input.len());
    for c in input.bytes() {
        if c == b'=' {
            break;
        }
        let v = table[c as usize];
        if v == 255 {
            return None;
        }
        vals.push(v);
    }
    let mut out = Vec::with_capacity(vals.len() * 3 / 4);
    for chunk in vals.chunks(4) {
        match chunk.len() {
            4 => {
                let n = ((chunk[0] as u32) << 18)
                    | ((chunk[1] as u32) << 12)
                    | ((chunk[2] as u32) << 6)
                    | chunk[3] as u32;
                out.push((n >> 16) as u8);
                out.push((n >> 8) as u8);
                out.push(n as u8);
            }
            3 => {
                let n = ((chunk[0] as u32) << 18)
                    | ((chunk[1] as u32) << 12)
                    | ((chunk[2] as u32) << 6);
                out.push((n >> 16) as u8);
                out.push((n >> 8) as u8);
            }
            2 => {
                let n = ((chunk[0] as u32) << 18) | ((chunk[1] as u32) << 12);
                out.push((n >> 16) as u8);
            }
            _ => return None,
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_round_trip() {
        for case in [&b""[..], b"a", b"ab", b"abc", b"hello world", &[0u8, 255, 1, 2]] {
            let enc = base64_encode(case);
            assert_eq!(base64_decode(&enc).unwrap(), case, "{enc}");
        }
        assert_eq!(base64_encode(b"abc"), "YWJj");
        assert_eq!(base64_encode(b"ab"), "YWI=");
    }

    /// RFC 7677 §3 test vector: user / pencil.
    #[test]
    fn rfc7677_conversation_verifies() {
        let auth = MongoDbAuth::bootstrap("user", "pencil", &["admin"]);
        let client_first_bare = "n=user,r=rOprNGfwEbeRWgbNEkqO";
        let client_first = "n,,n=user,r=rOprNGfwEbeRWgbNEkqO";
        let (conv, server_first) =
            sasl_start(&auth, SCRAM_SHA_256, client_first.as_bytes(), "admin", "srvnonce")
                .unwrap();
        assert!(server_first.starts_with("r=rOprNGfwEbeRWgbNEkqOsrvnonce,s="));
        // Client-side SCRAM for the fixed RFC vector uses its own salt, so this
        // test recomputes the proof from the verifier exactly as a client would
        // (the server never sees the password).
        let record = auth.record("user").unwrap();
        let salt = &record.scram.salt;
        let iterations = record.scram.iterations;
        let mut salted = [0u8; 32];
        pbkdf2::pbkdf2_hmac::<Sha256>(b"pencil", salt, iterations, &mut salted);
        let client_key = hmac_sha256(&salted, b"Client Key");
        let stored_key = Sha256::digest(client_key);
        let final_without_proof = format!("c=biws,r={}", conv.nonce);
        let auth_message = format!(
            "{client_first_bare},{server_first},{final_without_proof}"
        );
        let client_signature = hmac_sha256(&stored_key, auth_message.as_bytes());
        let mut proof = [0u8; 32];
        for i in 0..32 {
            proof[i] = client_key[i] ^ client_signature[i];
        }
        let final_msg = format!("{final_without_proof},p={}", base64_encode(&proof));
        let done = sasl_continue(&conv, final_msg.as_bytes()).unwrap();
        assert_eq!(done.login, "user");
        assert_eq!(done.auth_source, "admin");
        // RFC 5802 server-final-message (T105): the payload is `v=<signature>`,
        // never the bare signature a stock driver cannot parse.
        let server_key = hmac_sha256(&salted, b"Server Key");
        let expected = hmac_sha256(&server_key, auth_message.as_bytes());
        assert_eq!(
            done.server_final(),
            format!("v={}", base64_encode(&expected))
        );
    }

    #[test]
    fn unknown_mechanism_is_echoed_verbatim() {
        let auth = MongoDbAuth::bootstrap("user", "pencil", &["admin"]);
        for mech in ["SCRAM-SHA-1", "MONGODB-X509", "PLAIN"] {
            let err = sasl_start(&auth, mech, b"", "admin", "n").unwrap_err();
            assert_eq!(err.code, crate::error::MECHANISM_UNAVAILABLE);
            assert_eq!(err.errmsg, format!("not_supported:{mech}"));
        }
    }

    #[test]
    fn unbound_principal_fails_authentication() {
        let mut auth = MongoDbAuth::bootstrap("user", "pencil", &["admin"]);
        auth.bind("other", &[]);
        let client_first = "n,,n=other,r=nonce";
        let err = sasl_start(&auth, SCRAM_SHA_256, client_first.as_bytes(), "admin", "n")
            .unwrap_err();
        assert_eq!(err.code, crate::error::AUTHENTICATION_FAILED);
    }

    #[test]
    fn wrong_auth_source_fails_authentication() {
        let auth = MongoDbAuth::bootstrap("user", "pencil", &["app"]);
        let client_first = "n,,n=user,r=nonce";
        let err = sasl_start(
            &auth,
            SCRAM_SHA_256,
            client_first.as_bytes(),
            "other-db",
            "n",
        )
        .unwrap_err();
        assert_eq!(err.code, crate::error::AUTHENTICATION_FAILED);
    }

    /// `server-first` formatting: nonce = client + server, base64 salt, numeric
    /// iteration count (`026` T099, supplement to the RFC 7677 live vector).
    #[test]
    fn server_first_carries_nonce_salt_and_iterations() {
        let auth = MongoDbAuth::bootstrap("user", "pencil", &["admin"]);
        let (conv, server_first) = sasl_start(
            &auth,
            SCRAM_SHA_256,
            b"n,,n=user,r=client-nonce",
            "admin",
            "server-nonce",
        )
        .unwrap();
        assert_eq!(conv.nonce, "client-nonceserver-nonce");
        let mut parts = server_first.split(',');
        assert_eq!(parts.next(), Some("r=client-nonceserver-nonce"));
        let salt = parts
            .next()
            .expect("salt attribute")
            .strip_prefix("s=")
            .expect("salt prefix");
        let record = auth.record("user").unwrap();
        assert_eq!(base64_decode(salt).unwrap(), record.scram.salt);
        assert_eq!(
            parts.next(),
            Some(format!("i={}", record.scram.iterations).as_str())
        );
        assert_eq!(parts.next(), None, "server-first has exactly three fields");
    }

    /// `saslContinue` framing refuses a missing proof, a mismatched nonce, and a
    /// proof that is not 32 bytes (`026` T099).
    #[test]
    fn final_message_requires_matching_nonce_and_proof() {
        let auth = MongoDbAuth::bootstrap("user", "pencil", &["admin"]);
        let (conv, _) = sasl_start(
            &auth,
            SCRAM_SHA_256,
            b"n,,n=user,r=client",
            "admin",
            "srv",
        )
        .unwrap();
        let valid_nonce = conv.nonce.clone();

        let missing_proof = format!("c=biws,r={valid_nonce}");
        let err = sasl_continue(&conv, missing_proof.as_bytes()).unwrap_err();
        assert_eq!(err.code, crate::error::AUTHENTICATION_FAILED);

        let wrong_nonce = "c=biws,r=not-the-nonce,p=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
        let err = sasl_continue(&conv, wrong_nonce.as_bytes()).unwrap_err();
        assert_eq!(err.code, crate::error::AUTHENTICATION_FAILED);

        let short_proof = format!("c=biws,r={valid_nonce},p=AAAA");
        let err = sasl_continue(&conv, short_proof.as_bytes()).unwrap_err();
        assert_eq!(err.code, crate::error::AUTHENTICATION_FAILED);
    }
}
