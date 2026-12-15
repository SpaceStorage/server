//! Client idempotency token and expected-version compare (030 FR-007, FR-009).
//!
//! These live in `spacestorage-types`, beside the `op_id`/HLC vocabulary,
//! because `spacestorage-replication` must carry them in `Put`/`Delete`/
//! `ReplicationFrame` and replication must not depend on `spacestorage-commit`.
//! `crates/commit` re-exports both, so a handler still has one import.

use serde::{Deserialize, Serialize};
use spacestorage_clocks::HlcStamp;
use uuid::Uuid;

/// A client idempotency token: an opaque 16-byte value.
///
/// A newtype rather than a bare `[u8; 16]` or a `Uuid`, so it cannot be confused
/// with an `op_id` in a signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct IdempotencyToken([u8; 16]);

/// Why a token was refused. A token is never truncated or zero-padded: a
/// malformed one is refused by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum IdempotencyTokenError {
    #[error("idempotency token must be 16 bytes, got {0}")]
    BadLength(usize),
    #[error("idempotency token must be 32 hex characters")]
    BadHex,
}

impl IdempotencyToken {
    /// The only accepted wire length.
    pub const LEN: usize = 16;

    pub const fn from_bytes(bytes: [u8; Self::LEN]) -> Self {
        Self(bytes)
    }

    /// Validating constructor. A slice of any other length is refused.
    pub fn from_slice(bytes: &[u8]) -> Result<Self, IdempotencyTokenError> {
        let array: [u8; Self::LEN] = bytes
            .try_into()
            .map_err(|_| IdempotencyTokenError::BadLength(bytes.len()))?;
        Ok(Self(array))
    }

    /// The hex form every text carrier (HTTP header, `SET LOCAL`, REDIS command)
    /// uses.
    pub fn parse_hex(text: &str) -> Result<Self, IdempotencyTokenError> {
        if text.len() != Self::LEN * 2 {
            return Err(IdempotencyTokenError::BadHex);
        }
        let mut bytes = [0u8; Self::LEN];
        for (index, chunk) in text.as_bytes().chunks_exact(2).enumerate() {
            let pair = std::str::from_utf8(chunk).map_err(|_| IdempotencyTokenError::BadHex)?;
            bytes[index] =
                u8::from_str_radix(pair, 16).map_err(|_| IdempotencyTokenError::BadHex)?;
        }
        Ok(Self(bytes))
    }

    pub fn as_bytes(&self) -> &[u8; Self::LEN] {
        &self.0
    }

    pub fn to_hex(&self) -> String {
        self.to_string()
    }
}

impl std::fmt::Display for IdempotencyToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

/// The committed version a client believes is current.
///
/// `Absent` is `NX` ("the key has no committed version"), `AnyPresent` is `XX`,
/// and `Exact` names one committed `(op_id, hlc)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExpectedVersion {
    Absent,
    AnyPresent,
    Exact { op_id: Uuid, hlc: HlcStamp },
}

impl ExpectedVersion {
    pub fn exact(op_id: Uuid, hlc: HlcStamp) -> Self {
        Self::Exact { op_id, hlc }
    }

    /// Does `current` (the stored `(op_id, hlc)`, or `None` when the key has no
    /// committed version) satisfy this expectation? A mismatch appends nothing
    /// and never falls back to an unconditional write.
    pub fn matches(&self, current: Option<(&Uuid, &HlcStamp)>) -> bool {
        match (self, current) {
            (Self::Absent, None) => true,
            (Self::Absent, Some(_)) => false,
            (Self::AnyPresent, None) => false,
            (Self::AnyPresent, Some(_)) => true,
            (Self::Exact { op_id, hlc }, Some((stored_op_id, stored_hlc))) => {
                op_id == stored_op_id && hlc == stored_hlc
            }
            (Self::Exact { .. }, None) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamp() -> HlcStamp {
        HlcStamp {
            domain_id: "lab".into(),
            physical_micros: 1_700_000_000_000_000,
            logical: 2,
            node_id: Uuid::from_u128(7),
        }
    }

    #[test]
    fn idempotency_token_round_trips_through_serde() {
        let token = IdempotencyToken::from_bytes([0xab; 16]);
        let json = serde_json::to_string(&token).expect("serialize");
        let back: IdempotencyToken = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, token);
        assert_eq!(token.as_bytes(), &[0xab; 16]);
    }

    #[test]
    fn expected_version_round_trips_through_serde() {
        for value in [
            ExpectedVersion::Absent,
            ExpectedVersion::AnyPresent,
            ExpectedVersion::Exact {
                op_id: Uuid::from_u128(3),
                hlc: stamp(),
            },
        ] {
            let json = serde_json::to_string(&value).expect("serialize");
            let back: ExpectedVersion = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(back, value);
        }
    }

    #[test]
    fn a_malformed_token_length_is_refused() {
        assert_eq!(
            IdempotencyToken::from_slice(&[1; 15]).unwrap_err(),
            IdempotencyTokenError::BadLength(15)
        );
        assert_eq!(
            IdempotencyToken::from_slice(&[1; 17]).unwrap_err(),
            IdempotencyTokenError::BadLength(17)
        );
        assert!(IdempotencyToken::from_slice(&[1; 16]).is_ok());
        assert_eq!(
            IdempotencyToken::parse_hex("abcd").unwrap_err(),
            IdempotencyTokenError::BadHex
        );
    }

    #[test]
    fn the_hex_form_round_trips() {
        let token = IdempotencyToken::from_bytes([0x0f; 16]);
        assert_eq!(token.to_hex(), "0f".repeat(16));
        assert_eq!(
            IdempotencyToken::parse_hex(&token.to_hex()).expect("parse"),
            token
        );
    }

    #[test]
    fn expected_version_matches_absent_present_and_exact() {
        let op_id = Uuid::from_u128(3);
        let hlc = stamp();
        assert!(ExpectedVersion::Absent.matches(None));
        assert!(!ExpectedVersion::Absent.matches(Some((&op_id, &hlc))));
        assert!(!ExpectedVersion::AnyPresent.matches(None));
        assert!(ExpectedVersion::AnyPresent.matches(Some((&op_id, &hlc))));
        assert!(ExpectedVersion::exact(op_id, hlc.clone()).matches(Some((&op_id, &hlc))));
        assert!(
            !ExpectedVersion::exact(op_id, hlc.clone()).matches(Some((&Uuid::from_u128(4), &hlc)))
        );
        assert!(!ExpectedVersion::exact(op_id, hlc).matches(None));
    }
}
