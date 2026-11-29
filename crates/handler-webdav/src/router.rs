//! Method/path → operation routing and the single `compat::classify_outcome`
//! gate for the WebDAV dialect (022 T017/T021; FR-004/FR-021; `015`).
//!
//! **Single classify call site.** Every WebDAV method MUST be classified
//! *before* routing or lowering to a `LogicalRequest`. `MustNot` returns the
//! named refuse code and no IR runs.
//!
//! Path model (R4): the first path segment is the **container** in the
//! credential-bound namespace; `/` is the namespace root; the remainder is the
//! object **key**. No namespace prefix ever appears in a WebDAV path.

use std::collections::HashMap;

use spacestorage_compat::{ClassifyOutcome, CompatError, DialectProfile, ProtocolId, classify_outcome};

/// The one classify gate. `Err` is the stable named code for a `MustNot` verb
/// (`compat_must_not`, with the offending verb preserved in the error).
pub fn classify_gate(profile: DialectProfile, verb: &str) -> Result<(), CompatError> {
    match classify_outcome(profile, ProtocolId::WebDav, verb) {
        ClassifyOutcome::Must => Ok(()),
        ClassifyOutcome::MustNot(err) => Err(err),
    }
}

/// A resolved WebDAV request target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    /// Raw (query-stripped) absolute path, e.g. `/{container}/a/b`.
    pub path: String,
    /// Container (S3 bucket) — the first path segment. `None` for the root `/`.
    pub container: Option<String>,
    /// Object key within the container; `None` when the path addresses the
    /// collection itself (or the namespace root).
    pub key: Option<String>,
}

impl Route {
    /// Split a request target into `(container, key)`, percent-decoding each
    /// segment per RFC 3986. `None` container ⇒ namespace root.
    pub fn parse(target: &str) -> Result<Self, &'static str> {
        let path = target.split('?').next().unwrap_or(target).to_string();
        let decoded_path = percent_decode(&path);
        let trimmed = decoded_path.strip_prefix('/').unwrap_or(&decoded_path).to_string();
        if trimmed.is_empty() {
            return Ok(Route {
                path,
                container: None,
                key: None,
            });
        }
        let (container, key) = match trimmed.split_once('/') {
            None => (decoded_path.trim_start_matches('/').to_string(), None),
            Some((c, rest)) => (
                c.to_string(),
                if rest.is_empty() {
                    None
                } else {
                    Some(rest.to_string())
                },
            ),
        };
        if container.is_empty() {
            return Err("empty container");
        }
        Ok(Route {
            path,
            container: Some(container),
            key,
        })
    }

    /// True when the path addresses the collection (container) itself.
    pub fn is_collection(&self) -> bool {
        self.container.is_some() && self.key.is_none()
    }

    /// Namespace-root address (`/`).
    pub fn is_root(&self) -> bool {
        self.container.is_none()
    }
}

/// RFC 3986 percent-decoding (invalid escapes are passed through literally).
pub fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""), 16)
            {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The `Allow` method set advertised by `OPTIONS` (FR-002).
pub const ALLOW_METHODS: &str = "OPTIONS, GET, HEAD, PUT, DELETE, PROPFIND, PROPPATCH, MKCOL, COPY, MOVE, LOCK, UNLOCK, REPORT";

/// Case-insensitive header lookup over a parsed request's header list.
pub fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// All values for a (possibly repeated) header, case-insensitively.
pub fn header_values<'a>(headers: &'a [(String, String)], name: &str) -> Vec<&'a str> {
    headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
        .collect()
}

/// Parse the `Depth` header. WebDAV collection probes default to `infinity`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Depth {
    Zero,
    One,
    Infinity,
}

impl Depth {
    pub fn parse(value: Option<&str>) -> Depth {
        match value.map(|v| v.trim().to_ascii_lowercase()) {
            Some(ref v) if v == "0" => Depth::Zero,
            Some(ref v) if v == "1" => Depth::One,
            _ => Depth::Infinity,
        }
    }
}

/// `X-SpaceStorage-Opt-*` pairs (name → value) from the request headers (R6).
pub fn option_pairs(headers: &[(String, String)]) -> Vec<(String, String)> {
    let mut seen: HashMap<String, String> = HashMap::new();
    for (k, v) in headers {
        let lower = k.to_ascii_lowercase();
        if let Some(name) = lower.strip_prefix("x-spacestorage-opt-") {
            seen.insert(name.to_string(), v.clone());
        }
    }
    seen.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn must_verb_passes_the_gate() {
        for profile in [DialectProfile::HandlersComplete, DialectProfile::CompleteProduct] {
            for verb in ["OPTIONS", "GET", "PUT", "PROPFIND", "LOCK", "REPORT"] {
                assert!(classify_gate(profile, verb).is_ok(), "{profile:?} {verb}");
            }
        }
    }

    #[test]
    fn unsupported_verb_is_refused_before_routing() {
        let err = classify_gate(DialectProfile::CompleteProduct, "ACL").unwrap_err();
        assert_eq!(err.code(), "compat_must_not");
        assert_eq!(
            err,
            CompatError::CompatMustNot {
                protocol: "webdav".into(),
                verb: "ACL".into(),
            }
        );
    }

    #[test]
    fn first_binary_refuses_every_webdav_verb() {
        // No handler in the FirstBinary build set → even GET is MustNot (FR-013).
        assert!(classify_gate(DialectProfile::FirstBinary, "GET").is_err());
    }

    #[test]
    fn route_splits_container_and_key() {
        let r = Route::parse("/c/a/b/c").unwrap();
        assert_eq!(r.container.as_deref(), Some("c"));
        assert_eq!(r.key.as_deref(), Some("a/b/c"));
        assert!(!r.is_collection());
    }

    #[test]
    fn route_collection_and_root() {
        let c = Route::parse("/c").unwrap();
        assert_eq!(c.container.as_deref(), Some("c"));
        assert_eq!(c.key, None);
        assert!(c.is_collection());
        // trailing slash is still the collection
        let c2 = Route::parse("/c/").unwrap();
        assert_eq!(c2.key, None);
        let root = Route::parse("/").unwrap();
        assert!(root.is_root());
    }

    #[test]
    fn route_percent_decodes() {
        let r = Route::parse("/c/a%20b").unwrap();
        assert_eq!(r.key.as_deref(), Some("a b"));
    }

    #[test]
    fn query_string_is_stripped() {
        let r = Route::parse("/c/k?x=1").unwrap();
        assert_eq!(r.container.as_deref(), Some("c"));
        assert_eq!(r.key.as_deref(), Some("k"));
    }
}
