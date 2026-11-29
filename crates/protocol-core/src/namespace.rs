//! Namespace binding helpers (`002` FR-009/FR-009a).
//!
//! Most protocols let the client select a namespace (`ClientSelected`). The
//! Prometheus entrypoint does not: the namespace is `CredentialBound`, so no
//! namespace may appear in the request path, the query string or a tenant
//! header (`021` FR-070). Reaching another namespace requires another
//! credential, never a request parameter.

use crate::signature::ProtocolFamily;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamespaceSource {
    ClientSelected,
    CredentialBound,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundNamespace {
    pub name: String,
    pub source: NamespaceSource,
}

/// Header some protocols use for a client-selected namespace. A
/// credential-bound surface refuses it by name.
pub const NAMESPACE_HEADER: &str = "X-SpaceStorage-Namespace";
/// Query parameter some protocols use for a client-selected namespace.
pub const NAMESPACE_QUERY_PARAM: &str = "namespace";

/// How a family binds its namespace.
pub fn namespace_source(family: ProtocolFamily) -> NamespaceSource {
    match family {
        ProtocolFamily::Prometheus => NamespaceSource::CredentialBound,
        _ => NamespaceSource::ClientSelected,
    }
}

/// A refusal to bind a namespace on a credential-bound surface. The element is
/// named so the handler can answer with the named engine reason.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NamespaceBindingError {
    #[error("credential_bound_namespace: element={element} presented={presented}")]
    ClientSuppliedNamespace {
        element: &'static str,
        presented: String,
    },
}

/// Bind the credential's namespace, refusing any client-supplied namespace.
///
/// A credential-bound surface never lets the request widen its reach: a
/// namespace in the path, the query string or the tenant header is refused
/// naming the element, even when it happens to equal the credential's own
/// namespace (so a client cannot come to depend on it).
pub fn bind_credential_namespace(
    credential_namespace: &str,
    presented_in_path: Option<&str>,
    presented_in_query: Option<&str>,
    presented_in_header: Option<&str>,
) -> Result<BoundNamespace, NamespaceBindingError> {
    for (element, presented) in [("path", presented_in_path), ("query", presented_in_query)] {
        if let Some(presented) = presented {
            if !presented.is_empty() {
                return Err(NamespaceBindingError::ClientSuppliedNamespace {
                    element,
                    presented: presented.to_string(),
                });
            }
        }
    }
    if let Some(presented) = presented_in_header {
        if !presented.is_empty() {
            return Err(NamespaceBindingError::ClientSuppliedNamespace {
                element: "header",
                presented: presented.to_string(),
            });
        }
    }
    if credential_namespace.is_empty() {
        return Err(NamespaceBindingError::ClientSuppliedNamespace {
            element: "credential",
            presented: String::new(),
        });
    }
    Ok(BoundNamespace {
        name: credential_namespace.to_string(),
        source: NamespaceSource::CredentialBound,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prometheus_is_credential_bound_and_others_are_client_selected() {
        assert_eq!(
            namespace_source(ProtocolFamily::Prometheus),
            NamespaceSource::CredentialBound
        );
        assert_eq!(
            namespace_source(ProtocolFamily::S3),
            NamespaceSource::ClientSelected
        );
    }

    #[test]
    fn a_credential_bound_surface_refuses_every_client_supplied_namespace() {
        let bound =
            bind_credential_namespace("metrics", None, None, None).expect("credential binds");
        assert_eq!(bound.name, "metrics");
        assert_eq!(bound.source, NamespaceSource::CredentialBound);

        for (path, query, header, element) in [
            (Some("acme"), None, None, "path"),
            (None, Some("acme"), None, "query"),
            (None, None, Some("acme"), "header"),
        ] {
            let error = bind_credential_namespace("metrics", path, query, header).unwrap_err();
            assert!(error.to_string().contains(element), "{element}: {error}");
        }
        // An empty presentation is not a namespace selector.
        assert!(bind_credential_namespace("metrics", Some(""), Some(""), Some("")).is_ok());
    }

    #[test]
    fn an_empty_credential_cannot_bind() {
        let error = bind_credential_namespace("", None, None, None).unwrap_err();
        assert!(error.to_string().contains("credential"), "{error}");
    }
}
