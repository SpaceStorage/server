//! Idempotency token carrier on the native `custom_payload` map (`030` T102).

use crate::ast::{BatchStatement, Statement};
use spacestorage_types::IdempotencyToken;

/// Custom-payload key matching `X-SS-Idempotency-Key` from the unified commit plan.
pub const CUSTOM_PAYLOAD_KEY: &str = "X-SS-Idempotency-Key";

/// Parse an optional token from the v4/v5 `custom_payload` map (UTF-8 hex).
pub fn token_from_custom_payload(
    payload: &std::collections::BTreeMap<String, Vec<u8>>,
) -> Result<Option<IdempotencyToken>, String> {
    let Some(raw) = payload.get(CUSTOM_PAYLOAD_KEY) else {
        return Ok(None);
    };
    let text = std::str::from_utf8(raw)
        .map_err(|_| format!("malformed_idempotency_key:{CUSTOM_PAYLOAD_KEY}"))?
        .trim();
    if text.is_empty() {
        return Err(format!("malformed_idempotency_key:{CUSTOM_PAYLOAD_KEY}"));
    }
    IdempotencyToken::parse_hex(text)
        .map(Some)
        .map_err(|_| format!("malformed_idempotency_key:{text}"))
}

/// True when the statement is an LWT (`IF` / `IF NOT EXISTS`), which cannot carry a token.
pub fn statement_is_lwt(statement: &Statement) -> bool {
    match statement {
        Statement::Insert(insert) => insert.if_not_exists,
        Statement::Update(update) => !update.conditions.is_empty() || update.if_exists,
        Statement::Delete(delete) => !delete.conditions.is_empty() || delete.if_exists,
        Statement::Batch(batch) => batch.statements.iter().any(|entry| match entry {
            BatchStatement::Insert(insert) => insert.if_not_exists,
            BatchStatement::Update(update) => {
                !update.conditions.is_empty() || update.if_exists
            }
            BatchStatement::Delete(delete) => {
                !delete.conditions.is_empty() || delete.if_exists
            }
        }),
        _ => false,
    }
}

pub fn refuse_token_on_lwt(
    statement: &Statement,
    token: Option<IdempotencyToken>,
) -> Result<(), String> {
    if token.is_some() && statement_is_lwt(statement) {
        return Err("idempotency_token_refused_on_lwt".into());
    }
    Ok(())
}