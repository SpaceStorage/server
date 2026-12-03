//! SQL and PPL — two front ends that lower onto the one query plan
//! (`T174`–`T178`; `FR-OS-1201`–`FR-OS-1209`).
//!
//! ```text
//! SQL source ─┐
//!             ├─▶ parser (positions) ─▶ planner ─▶ SearchRequest + aggs
//! PPL source ─┘                                     │
//!                          DSL JSON ─▶ parse_search_request ─▶ same executor
//! ```
//!
//! There is no second planner and no second executor: [`planner::plan`] builds
//! the exact [`crate::query::SearchRequest`] the DSL parser builds, and
//! `query::exec` runs it. [`compat`] only projects the real response onto the
//! documented `schema`/`datarows` envelope.

pub mod compat;
pub mod parser;
pub mod planner;
pub mod ppl;

pub use compat::{close_cursor, CursorState, Page};
pub use parser::{
    parse_filter_text, parse_having_text, parse_sql, AggFunc, CmpOp, Filter, Having, HavingValue,
    OrderBy, OrderTarget, SelectItem, SqlQuery,
};
pub use planner::{explain, plan, request_to_dsl, Plan};
pub use ppl::parse_ppl;
