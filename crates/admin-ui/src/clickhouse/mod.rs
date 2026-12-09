//! The ClickHouse console's shell presence (`025` W6, `FR-CH-222`–`FR-CH-227`).
//!
//! This module owns only what the shell renders: the `/ui/ch` tab markup and the
//! console assets. The panels themselves are served by the node, next to the
//! ClickHouse engine they read (`crates/node/src/handler/clickhouse_ui`), so
//! `spacestorage-admin-ui` declares no engine dependency at all — the first
//! binary's dependency closure stays free of the analytics stack while a build
//! without `ch-ui` still links no console code.
//!
//! The shell lists the section only when the node reports an engine
//! (`ShellOptions::clickhouse`), and a node without one mounts no `/ui/ch` page
//! and no `/v1/ch/*` route: a panel with no backend is absent, not empty.

mod pages;

pub use pages::{CH_UI_CSS, CH_UI_JS, ch_ui_panel, ch_ui_style_href};
