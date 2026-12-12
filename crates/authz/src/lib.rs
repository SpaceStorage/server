//! AuthZ — principals, SCRAM, permissions, sessions, bootstrap, audit (014).
//! Master-key / envelope live in `spacestorage-crypto`, not here.

pub mod access_key;
pub mod affordances;
pub mod grant;
pub mod audit;
pub mod bootstrap;
pub mod error;
pub mod permission;
pub mod principal;
pub mod scram;
pub mod session;

pub use access_key::{AccessKeyRecord, AccessKeyStore};
pub use error::AuthzError;
pub use permission::{role_put_custom, Authorizer, CustomRole, Resource, Verb};
pub use principal::{
    BasicVerifier, DigestHa1ByRealm, LoginName, PrincipalId, PrincipalRecord, PrincipalStore,
};
pub use affordances::{affordances_for_grant, affordances_for_session, Affordances};
pub use grant::{
    compute_effective_grant, BindingView, EffectiveGrant, GrantInputs,
};
pub use audit::{AuditEntry, AuditListError, AuditListParams, AuditLog, SharedAuditLog};
pub use session::{csrf_tokens_equal, Session, SessionToken, SessionTokenStore};

pub const SCRAM_ITERATIONS_DEFAULT: u32 = 16384;

/// First-binary FR-017: namespace-bound non-admin principals get implicit
/// `{READ,WRITE,CREATE,DROP,CONFIGURE}` on that namespace only — not a stored role.
/// (Master-key material is `spacestorage_crypto::MasterKey`.)
pub fn first_binary_implicit_tenant_verbs() -> Verb {
    Verb::IMPLICIT_TENANT
}
