//! AuthZ — principals, SCRAM, permissions, sessions, bootstrap, audit (014).
//! Master-key / envelope live in `spacestorage-crypto`, not here.

pub mod access_key;
pub mod affordances;
pub mod audit;
pub mod bootstrap;
pub mod error;
pub mod grant;
pub mod permission;
pub mod principal;
pub mod scram;
pub mod session;

pub use access_key::{AccessKeyRecord, AccessKeyStore};
pub use affordances::{Affordances, affordances_for_grant, affordances_for_session};
pub use audit::{AuditEntry, AuditListError, AuditListParams, AuditLog, SharedAuditLog};
pub use error::AuthzError;
pub use grant::{BindingView, EffectiveGrant, GrantInputs, compute_effective_grant};
pub use permission::{Authorizer, CustomRole, Resource, Verb, role_put_custom};
pub use principal::{
    BasicVerifier, DigestHa1ByRealm, LoginName, PrincipalId, PrincipalRecord, PrincipalStore,
    session_still_valid,
};
pub use session::{
    Session, SessionToken, SessionTokenStore, csrf_tokens_equal, mint_hmac_session,
    validate_hmac_session,
};

pub const SCRAM_ITERATIONS_DEFAULT: u32 = 16384;

/// First-binary FR-017: namespace-bound non-admin principals get implicit
/// `{READ,WRITE,CREATE,DROP,CONFIGURE}` on that namespace only — not a stored role.
/// (Master-key material is `spacestorage_crypto::MasterKey`.)
pub fn first_binary_implicit_tenant_verbs() -> Verb {
    Verb::IMPLICIT_TENANT
}
