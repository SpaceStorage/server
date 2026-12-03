//! Time-series data streams (`023` Increment 7; `FR-OS-901`–`FR-OS-912`).
//!
//! A TSDS index is a mapping plus settings marker over the one search shard;
//! its search path is a projection onto the native `021` engine, never a second
//! time-series store. The modules split by concern:
//!
//! | Module | Owns |
//! |---|---|
//! | [`field`] | `date_nanos` parsing and dimension/metric designations |
//! | [`tsds`] | creation validation, descriptor and settings marker |
//! | [`validate`] | the mapping-update refusal taxonomy |
//! | [`projection`] | the native `021` projection and fold helpers |
//! | [`dsl`] | the `date_histogram` DSL lowered onto the projection |
//! | [`search`] | the `IndexEngine` time-series search entry point |

pub mod dsl;
pub mod field;
pub mod projection;
pub mod search;
pub mod tsds;
pub mod validate;
