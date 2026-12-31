//! MongoDB wire protocol (OP_MSG) handler — **complete product only** (`026`).
//!
//! One more protocol entrypoint on the existing single process: OP_MSG framing,
//! SCRAM-SHA-256 against the product `014` principal store, and commands that
//! lower onto the containers and the relational IR the product already has. It
//! grows no second storage engine, no second planner, and no replica set.
//!
//! The first binary forbids the `mongodb` handler name at validation time
//! (`entrypoint_unknown_handler`); `node` links this crate unconditionally and
//! there is no Cargo feature selecting it (research R7).
//!
//! Run the crate's unit tests with `cargo test -p spacestorage-handler-mongodb`;
//! protocol conformance lives in `crates/conformance/tests/mongodb_*.rs`.

pub mod auth;
pub mod commit_path;
pub mod command;
pub mod rename;
pub mod cursor;
pub mod error;
pub mod handler;
pub mod lower;
pub mod update;
pub mod wire;

/// Re-export the BSON codec so conformance harnesses encode/decode OP_MSG
/// documents through this crate and do not need their own `bson` dependency.
pub use bson;

pub use auth::{DatabaseScope, MongoDbAuth, SCRAM_SHA_256};
pub use error::MongoError;
pub use handler::{IdentityRefresh, MongoDbHandler, Session};
pub use wire::{HEADER_LEN, MAX_WRITE_BATCH_SIZE, OP_MSG, OpMsg};

/// Handler name used by `node` / `release-profile` inventories.
pub const HANDLER_NAME: &str = "mongodb";

/// Server default command deadline when the client omits `maxTimeMS`
/// (`contracts/concerns.md`).
pub const DEFAULT_COMMAND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// TTL background pass interval (`data-model.md` §9, research R11).
pub const TTL_PASS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

#[cfg(test)]
mod tests {
    use bson::Bson;

    use crate::command::{catalog_key_from_id, id_from_catalog_key};

    /// `026` T011: the canonical `_id` catalog key rule (data-model §3).
    #[test]
    fn catalog_key_from_id_round_trip() {
        // A plain UTF-8 string with no NUL and no `mdb1:` prefix is the key.
        let plain = Bson::String("user-42".into());
        assert_eq!(catalog_key_from_id(&plain), "user-42");
        assert_eq!(id_from_catalog_key("user-42"), Some(plain));

        // Everything else is `mdb1:` + lowercase hex of the canonical value.
        for id in [
            Bson::Int32(7),
            Bson::Int64(7),
            Bson::Double(1.5),
            Bson::Boolean(true),
            Bson::ObjectId(bson::oid::ObjectId::from_bytes([1; 12])),
            Bson::String("has\0nul".into()),
            Bson::String("mdb1:collision".into()),
        ] {
            let key = catalog_key_from_id(&id);
            assert!(key.starts_with("mdb1:"), "{key}");
            assert_eq!(key, key.to_lowercase());
            assert_eq!(id_from_catalog_key(&key).as_ref(), Some(&id), "{key}");
        }
        // The encoding cannot collide with itself.
        assert_ne!(catalog_key_from_id(&Bson::String("mdb1:x".into())), "mdb1:x");
    }
}
