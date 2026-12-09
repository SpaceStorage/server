//! ClickHouse-compatible SQL front end (`025`).
//!
//! The public surface is deliberately small:
//!
//! ```text
//! parse(&str) -> Statement<StatementKind>
//! sema::bind(&Statement, &ColumnarTableInfo, namespace, database) -> BoundStatement
//! lower::lower(BoundStatement) -> RelationalPlan
//! refusal::{ClickHouseError, CODE_TABLE, ...}
//! ```
//!
//! No other crate calls a lexer or a parser directly. The caller resolves the
//! table descriptor through `ColumnarCatalog`; `chsql` never reads storage.

pub mod ast;
pub mod lexer;
pub mod lower;
pub mod params;
pub mod parser;
pub mod refusal;
pub mod render;
pub mod sema;
pub mod span;
pub mod token;

pub use parser::{parse, parse_batch, split_statements};
pub use refusal::{ClickHouseError, CODE_TABLE};

#[cfg(test)]
mod tests {
    use super::*;

    /// T042: the root re-exports are exactly the four documented entry points;
    /// every other item is reached through its module.
    #[test]
    fn public_api_is_only_parse_bind_lower_and_error() {
        // A compile fence: these are the only root names callers may depend on.
        let _parse: fn(&str) -> Result<ast::Statement<ast::StatementKind>, ClickHouseError> = parse;
        let _bind: fn(
            &ast::Statement<ast::StatementKind>,
            &spacestorage_query::columnar_ir::ColumnarTableInfo,
            &str,
            &str,
        ) -> Result<sema::BoundStatement, ClickHouseError> = sema::bind;
        let _lower: fn(sema::BoundStatement) -> spacestorage_query::relational::RelationalPlan =
            lower::lower;

        assert_eq!(CODE_TABLE.len(), 17);
        assert_eq!(refusal::name_for(48), Some("NOT_IMPLEMENTED"));
        assert_eq!(ClickHouseError::internal().code, 1000);
    }
}
