//! Product `014` authentication for ClickHouse sessions (`025` T249).
//!
//! FR-CH-199 forbids a ClickHouse-specific shadow credential store: HTTP Basic,
//! `X-ClickHouse-User`/`X-ClickHouse-Key` and the native Hello user/password are
//! verified through [`spacestorage_authz::PrincipalStore`] — the same
//! [`PrincipalRecord::verify_basic`](spacestorage_authz::PrincipalRecord) the
//! rest of the product uses. The only ClickHouse-specific fact kept here is the
//! namespace each login is bound to (FR-CH-234), so a principal cannot present
//! another tenant's `?database=` or qualified table name.
//!
//! A handler without [`ClickHouseAuth`] keeps the historical `demo`/`demo`
//! compatibility path, exactly like the OpenSearch handler keeps its demo
//! credential until an identity store is wired into the node.

use std::collections::HashMap;
use std::sync::Arc;

use spacestorage_authz::principal::ScramVerifier;
use spacestorage_authz::{LoginName, PrincipalRecord, PrincipalStore, SCRAM_ITERATIONS_DEFAULT};

/// One login/password pair lifted from a transport credential field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Credentials {
    pub login: String,
    pub password: String,
}

/// The product credential store plus the tenant binding for each login.
#[derive(Clone, Default)]
pub struct ClickHouseAuth {
    principals: Arc<PrincipalStore>,
    bindings: HashMap<String, String>,
    /// Production mode: namespace binding is resolved from the projected
    /// cluster principal record (`namespace_binding` UUID) through the live
    /// tenancy registry. No static demo binding exists.
    tenancy: Option<Arc<spacestorage_tenancy::Tenancy>>,
    /// `031` FR-017: the explicit lab bootstrap login (`demo`/`demo` bound to
    /// `demo`). It is a test/lab identity, never accepted by a production
    /// `ClickHouseAuth` built with [`ClickHouseAuth::production`].
    lab_bootstrap: bool,
}

impl std::fmt::Debug for ClickHouseAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClickHouseAuth")
            .field("bindings", &self.bindings)
            .field("production", &self.tenancy.is_some())
            .field("lab_bootstrap", &self.lab_bootstrap)
            .finish()
    }
}

impl ClickHouseAuth {
    pub fn new(principals: Arc<PrincipalStore>) -> Self {
        Self {
            principals,
            bindings: HashMap::new(),
            tenancy: None,
            lab_bootstrap: false,
        }
    }

    /// `031` T101: production auth backed by the projected cluster
    /// `PrincipalStore`; each principal's namespace is resolved dynamically
    /// from its `namespace_binding` through the tenancy registry.
    pub fn production(
        principals: Arc<PrincipalStore>,
        tenancy: Arc<spacestorage_tenancy::Tenancy>,
    ) -> Self {
        Self {
            principals,
            bindings: HashMap::new(),
            tenancy: Some(tenancy),
            lab_bootstrap: false,
        }
    }

    pub fn is_production(&self) -> bool {
        self.tenancy.is_some()
    }

    /// Whether this store is the explicit non-production lab bootstrap login.
    pub fn is_lab_bootstrap(&self) -> bool {
        self.lab_bootstrap
    }

    /// Whether `login` holds cluster-admin scope. In production this requires
    /// an enabled projected principal with `cluster_admin = true`; in the
    /// non-production lab only the explicit bootstrap `admin` login is granted
    /// it. A tenant principal that happens to be named `admin` does not bypass
    /// namespace binding or role checks in production.
    pub fn is_cluster_admin(&self, login: &str) -> bool {
        if self.tenancy.is_some() {
            return self
                .principals
                .get(login)
                .filter(|record| record.enabled)
                .map(|record| record.cluster_admin)
                .unwrap_or(false);
        }
        self.lab_bootstrap && login == "admin"
    }

    /// `025` T252: the node-local bootstrap identity. It is an ordinary
    /// [`PrincipalRecord`] in the shared `014` store — not a ClickHouse
    /// shadow credential — bound to one namespace, exactly like
    /// `UserStore::demo()` on the PostgreSQL adapter.
    pub fn bootstrap(
        login: impl Into<String>,
        password: &str,
        namespace: impl Into<String>,
    ) -> Self {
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
        record.set_password(password, &[], id.as_bytes().to_vec(), 2048);
        let principals = Arc::new(PrincipalStore::new());
        principals.insert(record);
        let mut auth = Self::new(principals).bind(login, namespace);
        auth.lab_bootstrap = true;
        auth
    }

    /// Confine `login` to `namespace` (FR-CH-234). The binding is the same
    /// namespace name the registry and the columnar catalog key tables by.
    pub fn bind(mut self, login: impl Into<String>, namespace: impl Into<String>) -> Self {
        self.bindings.insert(login.into(), namespace.into());
        self
    }

    pub fn principals(&self) -> &PrincipalStore {
        &self.principals
    }

    /// Verify a password against the shared `014` record. A disabled or missing
    /// principal never authenticates (`PrincipalStore::authenticate`).
    pub fn verify(&self, login: &str, password: &str) -> bool {
        self.principals.authenticate(login, password).is_some()
    }

    /// The namespace a login is confined to, if it has a binding.
    pub fn namespace_of(&self, login: &str) -> Option<String> {
        if let Some(tenancy) = &self.tenancy {
            let record = self.principals.get(login)?;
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
        self.bindings.get(login).cloned()
    }
}

/// Lift Basic credentials from an HTTP `Authorization` header, or from the
/// ClickHouse `X-ClickHouse-User` / `X-ClickHouse-Key` pair.
pub fn credentials_from_headers(headers: &HashMap<String, String>) -> Option<Credentials> {
    if let Some(auth) = headers.get("authorization") {
        if let Some(rest) = auth.strip_prefix("Basic ").or_else(|| {
            auth.get(..6)
                .filter(|scheme| scheme.eq_ignore_ascii_case("basic "))
                .map(|_| &auth[6..])
        }) {
            let decoded = decode_basic(rest.trim())?;
            let (login, password) = decoded.split_once(':')?;
            return Some(Credentials {
                login: login.to_string(),
                password: password.to_string(),
            });
        }
    }
    let login = headers.get("x-clickhouse-user")?;
    Some(Credentials {
        login: login.clone(),
        password: headers
            .get("x-clickhouse-key")
            .cloned()
            .unwrap_or_default(),
    })
}

/// Lift ClickHouse's `?user=&password=` query credentials.
pub fn credentials_from_query(user: Option<&str>, password: Option<&str>) -> Option<Credentials> {
    Some(Credentials {
        login: user?.to_string(),
        password: password.unwrap_or_default().to_string(),
    })
}

/// Minimal base64 decoder for HTTP Basic (`ClickHouse` clients base64-encode
/// exactly `login:password`).
pub fn decode_basic(b64: &str) -> Option<String> {
    fn val(c: u8) -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes = b64.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 3 < bytes.len() || (i < bytes.len() && bytes[i] != b'=') {
        if i + 3 >= bytes.len() {
            break;
        }
        let a = val(bytes[i])?;
        let b = val(bytes[i + 1])?;
        let c = if bytes[i + 2] == b'=' {
            0
        } else {
            val(bytes[i + 2])?
        };
        let d = if bytes[i + 3] == b'=' {
            0
        } else {
            val(bytes[i + 3])?
        };
        out.push((a << 2) | (b >> 4));
        if bytes[i + 2] != b'=' {
            out.push((b << 4) | (c >> 2));
        }
        if bytes[i + 3] != b'=' {
            out.push((c << 6) | d);
        }
        i += 4;
        if i >= bytes.len() {
            break;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_authz::principal::ScramVerifier;
    use spacestorage_authz::{LoginName, PrincipalRecord, SCRAM_ITERATIONS_DEFAULT};
    use uuid::Uuid;

    fn record(login: &str, password: &str) -> PrincipalRecord {
        let id = Uuid::new_v4();
        let mut record = PrincipalRecord {
            id,
            login: LoginName::parse(login).unwrap(),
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
            bootstrap: false,
            namespace_binding: None,
            cluster_admin: false,
        };
        record.set_password(password, &[], id.as_bytes().to_vec(), 2048);
        record
    }

    #[test]
    fn bootstrap_principal_is_an_ordinary_store_record_bound_to_one_namespace() {
        let auth = ClickHouseAuth::bootstrap("demo", "demo", "demo");
        assert!(auth.verify("demo", "demo"));
        assert!(!auth.verify("demo", "wrong"));
        assert_eq!(auth.namespace_of("demo").as_deref(), Some("demo"));
        let record = auth.principals().get("demo").expect("bootstrap record");
        assert!(record.bootstrap, "the node bootstrap principal is marked");
        assert!(record.enabled);
    }

    #[test]
    fn credentials_are_verified_through_the_product_store_and_bound_to_one_namespace() {
        let store = Arc::new(PrincipalStore::new());
        store.insert(record("alice", "alice-pw"));
        let auth = ClickHouseAuth::new(Arc::clone(&store)).bind("alice", "alpha");

        assert!(auth.verify("alice", "alice-pw"));
        assert!(!auth.verify("alice", "wrong"));
        assert!(!auth.verify("missing", "alice-pw"));
        assert_eq!(auth.namespace_of("alice").as_deref(), Some("alpha"));
        assert_eq!(auth.namespace_of("bob"), None);
    }

    #[test]
    fn tenant_principal_named_admin_is_not_cluster_admin_in_production() {
        let tenancy = Arc::new(spacestorage_tenancy::Tenancy::new());
        let store = Arc::new(PrincipalStore::new());
        store.insert(record("admin", "tenant-pw"));
        let auth = ClickHouseAuth::production(Arc::clone(&store), Arc::clone(&tenancy));
        assert!(!auth.is_cluster_admin("admin"));
        assert!(auth.is_cluster_admin("missing") == false);
        let mut admin_record = record("root", "root-pw");
        admin_record.cluster_admin = true;
        store.insert(admin_record);
        assert!(auth.is_cluster_admin("root"));
        // Lab bootstrap keeps its explicit non-production admin convention.
        let lab = ClickHouseAuth::bootstrap("admin", "demo", "demo");
        assert!(lab.is_cluster_admin("admin"));
    }

    #[test]
    fn query_credentials_allow_empty_password_string_for_http_gate() {
        assert_eq!(
            credentials_from_query(Some("demo"), Some("")),
            Some(Credentials {
                login: "demo".into(),
                password: String::new(),
            })
        );
    }

    #[test]
    fn basic_and_clickhouse_headers_lift_the_same_credentials() {
        let basic = HashMap::from([(
            "authorization".to_string(),
            format!("Basic {}", base64("alice:alice-pw")),
        )]);
        assert_eq!(
            credentials_from_headers(&basic),
            Some(Credentials {
                login: "alice".into(),
                password: "alice-pw".into(),
            })
        );

        let chp = HashMap::from([
            ("x-clickhouse-user".to_string(), "alice".to_string()),
            ("x-clickhouse-key".to_string(), "alice-pw".to_string()),
        ]);
        assert_eq!(
            credentials_from_headers(&chp),
            Some(Credentials {
                login: "alice".into(),
                password: "alice-pw".into(),
            })
        );

        assert_eq!(
            credentials_from_query(Some("alice"), Some("alice-pw")),
            Some(Credentials {
                login: "alice".into(),
                password: "alice-pw".into(),
            })
        );
        assert_eq!(credentials_from_query(None, Some("x")), None);
    }

    /// Test-only encoder so this module can assert its own decoder.
    fn base64(text: &str) -> String {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let bytes = text.as_bytes();
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b = [
                chunk[0],
                chunk.get(1).copied().unwrap_or(0),
                chunk.get(2).copied().unwrap_or(0),
            ];
            out.push(ALPHABET[(b[0] >> 2) as usize] as char);
            out.push(ALPHABET[(((b[0] & 0x03) << 4) | (b[1] >> 4)) as usize] as char);
            if chunk.len() > 1 {
                out.push(ALPHABET[(((b[1] & 0x0f) << 2) | (b[2] >> 6)) as usize] as char);
            } else {
                out.push('=');
            }
            if chunk.len() > 2 {
                out.push(ALPHABET[(b[2] & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
        }
        out
    }
}
