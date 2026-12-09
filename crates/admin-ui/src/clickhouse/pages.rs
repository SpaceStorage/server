//! The `/ui/ch` panel markup and its assets.

use maud::{Markup, html};

/// The ClickHouse console stylesheet.
pub const CH_UI_CSS: &str = include_str!("../assets/ch-ui.css");
/// The ClickHouse console script (`FR-CH-222`–`FR-CH-232`).
pub const CH_UI_JS: &str = include_str!("../assets/ch-ui.js");

/// Stylesheet href the shell loads for the section.
pub fn ch_ui_style_href() -> &'static str {
    "/ui/assets/ch-ui.css"
}

/// The panel body. Every tab reads `/v1/ch/*`; a tab whose backend is absent is
/// never reached because a node without a ClickHouse engine does not serve
/// `/ui/ch` at all.
pub fn ch_ui_panel() -> Markup {
    html! {
        div id="ch-ui" class="ch-ui" data-ch-tab="catalog" {
            nav class="ch-tabs" role="tablist" aria-label="ClickHouse console" {
                button type="button" role="tab" class="ch-tab active" data-ch-tab="catalog" aria-selected="true" { "Catalog" }
                button type="button" role="tab" class="ch-tab" data-ch-tab="editor" aria-selected="false" { "SQL editor" }
                button type="button" role="tab" class="ch-tab" data-ch-tab="history" aria-selected="false" { "History" }
                button type="button" role="tab" class="ch-tab" data-ch-tab="browse" aria-selected="false" { "Browse" }
                button type="button" role="tab" class="ch-tab" data-ch-tab="parts" aria-selected="false" { "Parts" }
                button type="button" role="tab" class="ch-tab" data-ch-tab="views" aria-selected="false" { "Views" }
                button type="button" role="tab" class="ch-tab" data-ch-tab="operations" aria-selected="false" { "Operations" }
            }

            section class="ch-panel" data-ch-panel="catalog" {
                div class="ch-row" {
                    label class="ch-field" {
                        span { "Database" }
                        input id="ch-catalog-db" type="text" autocomplete="off" placeholder="tenant / database";
                    }
                    button id="ch-catalog-load" type="button" { "Load" }
                }
                p id="ch-catalog-status" class="ch-status" role="status" {}
                div id="ch-catalog-databases" class="ch-block" {}
                div id="ch-catalog-tables" class="ch-block" {}
                div id="ch-catalog-detail" class="ch-block" {}
            }

            section class="ch-panel" data-ch-panel="editor" hidden {
                div class="ch-row" {
                    label class="ch-field" {
                        span { "Database" }
                        input id="ch-editor-db" type="text" autocomplete="off" placeholder="database";
                    }
                    button id="ch-editor-run" type="button" { "Run" }
                    button id="ch-editor-plan" type="button" class="secondary" { "Plan" }
                    button id="ch-editor-complete" type="button" class="secondary" { "Complete" }
                }
                textarea id="ch-editor-sql" rows="8" spellcheck="false"
                    placeholder="SELECT * FROM t LIMIT 100" {}
                p class="ch-hint" {
                    "Ctrl/Cmd + Enter runs the statement. Completion reads real "
                    "system tables for the database above."
                }
                div id="ch-editor-completions" class="ch-completions" hidden {}
                div class="ch-split" {
                    div class="ch-block" {
                        h3 { "Highlighting" }
                        pre id="ch-editor-highlight" class="ch-code" {}
                    }
                    div class="ch-block" {
                        h3 { "Result" }
                        div id="ch-editor-result" {}
                    }
                }
                p id="ch-editor-status" class="ch-status" role="status" {}
            }

            section class="ch-panel" data-ch-panel="history" hidden {
                div class="ch-row" {
                    label class="ch-field" {
                        span { "Database" }
                        input id="ch-history-db" type="text" autocomplete="off";
                    }
                    label class="ch-field" {
                        span { "Rows" }
                        input id="ch-history-limit" type="number" min="1" value="100";
                    }
                    button id="ch-history-load" type="button" { "Load" }
                }
                p id="ch-history-status" class="ch-status" role="status" {}
                div id="ch-history-list" class="ch-block" {}
                div id="ch-history-detail" class="ch-block" {}
            }

            section class="ch-panel" data-ch-panel="browse" hidden {
                div class="ch-row" {
                    label class="ch-field" { span { "Database" } input id="ch-browse-db" type="text" autocomplete="off"; }
                    label class="ch-field" { span { "Table" } input id="ch-browse-table" type="text" autocomplete="off"; }
                    button id="ch-browse-load" type="button" { "Load columns" }
                }
                div id="ch-browse-columns" class="ch-block" {}
                div class="ch-row" {
                    label class="ch-field" {
                        span { "Sort column" }
                        select id="ch-browse-sort" {}
                    }
                    label class="ch-field" {
                        span { "Direction" }
                        select id="ch-browse-direction" {
                            option value="asc" { "asc" }
                            option value="desc" { "desc" }
                        }
                    }
                    label class="ch-field" {
                        span { "Page size" }
                        input id="ch-browse-page-size" type="number" min="1" value="100";
                    }
                }
                div id="ch-browse-filters" class="ch-block" {}
                div class="ch-row" {
                    button id="ch-browse-add-filter" type="button" class="secondary" { "Add filter" }
                    button id="ch-browse-page" type="button" { "Read page" }
                    button id="ch-browse-prev" type="button" class="secondary" { "Previous" }
                    button id="ch-browse-next" type="button" class="secondary" { "Next" }
                }
                p id="ch-browse-status" class="ch-status" role="status" {}
                div id="ch-browse-result" class="ch-block" {}
                details class="ch-block" {
                    summary { "Insert rows" }
                    p class="ch-hint" {
                        "One JSON object per line, keyed by column name. Every row "
                        "is sent as one bounded INSERT through the same SQL path."
                    }
                    textarea id="ch-browse-insert" rows="4" spellcheck="false"
                        placeholder="{\"id\": 1, \"s\": \"a\"}" {}
                    div class="ch-row" {
                        button id="ch-browse-insert-run" type="button" { "Insert" }
                    }
                    p id="ch-browse-insert-status" class="ch-status" role="status" {}
                }
                details class="ch-block" {
                    summary { "Export" }
                    div class="ch-row" {
                        label class="ch-field" {
                            span { "Format" }
                            select id="ch-browse-export-format" {
                                option value="csv" { "CSV" }
                                option value="tsv" { "TSV" }
                                option value="jsonl" { "JSON lines" }
                            }
                        }
                        label class="ch-field" {
                            span { "Rows" }
                            input id="ch-browse-export-limit" type="number" min="1" value="10000";
                        }
                        button id="ch-browse-export" type="button" { "Download" }
                    }
                    p id="ch-browse-export-status" class="ch-status" role="status" {}
                }
            }

            section class="ch-panel" data-ch-panel="parts" hidden {
                div class="ch-row" {
                    label class="ch-field" { span { "Database" } input id="ch-parts-db" type="text" autocomplete="off"; }
                    label class="ch-field" { span { "Table" } input id="ch-parts-table" type="text" autocomplete="off"; }
                    label class="ch-field" {
                        span { "Partition id (for attach)" }
                        input id="ch-parts-attach-id" type="text" autocomplete="off";
                    }
                    button id="ch-parts-load" type="button" { "Load" }
                }
                p id="ch-parts-status" class="ch-status" role="status" {}
                div id="ch-parts-partitions" class="ch-block" {}
                div id="ch-parts-parts" class="ch-block" {}
                div id="ch-parts-indexes" class="ch-block" {}
            }

            section class="ch-panel" data-ch-panel="views" hidden {
                div class="ch-row" {
                    label class="ch-field" {
                        span { "Database (scope)" }
                        input id="ch-views-db" type="text" autocomplete="off" placeholder="tenant";
                    }
                    button id="ch-views-load" type="button" { "Load" }
                }
                p class="ch-hint" {
                    "Views and dictionaries are read from system.tables / "
                    "system.dictionaries / system.view_refreshes. Create them in the "
                    "SQL editor; drop and reload run as DDL through the same gate."
                }
                p id="ch-views-status" class="ch-status" role="status" {}
                div id="ch-views-views" class="ch-block" {}
                div id="ch-views-refreshes" class="ch-block" {}
                div id="ch-views-dictionaries" class="ch-block" {}
            }

            section class="ch-panel" data-ch-panel="operations" hidden {
                div class="ch-row" {
                    label class="ch-field" {
                        span { "Database (scope)" }
                        input id="ch-ops-db" type="text" autocomplete="off" placeholder="tenant";
                    }
                    label class="ch-field" {
                        span { "Rows" }
                        input id="ch-ops-limit" type="number" min="1" value="200";
                    }
                    button id="ch-ops-cluster" type="button" { "Cluster" }
                    button id="ch-ops-activity" type="button" { "Activity" }
                    button id="ch-ops-permissions" type="button" class="secondary" { "Permissions" }
                }
                p id="ch-ops-status" class="ch-status" role="status" {}
                div id="ch-ops-health" class="ch-block" {}
                div id="ch-ops-clusters" class="ch-block" {}
                div id="ch-ops-replicas" class="ch-block" {}
                div id="ch-ops-queues" class="ch-block" {}
                div id="ch-ops-merges" class="ch-block" {}
                div id="ch-ops-mutations" class="ch-block" {}
                div id="ch-ops-processes" class="ch-block" {}
                div id="ch-ops-metrics" class="ch-block" {}
                div id="ch-ops-permissions" class="ch-block" {}
                details class="ch-block" {
                    summary { "System table" }
                    div class="ch-row" {
                        label class="ch-field" {
                            span { "Table" }
                            input id="ch-ops-system-table" type="text" autocomplete="off" placeholder="settings";
                        }
                        button id="ch-ops-system-load" type="button" { "Read" }
                    }
                    p id="ch-ops-system-status" class="ch-status" role="status" {}
                    div id="ch-ops-system" class="ch-block" {}
                }
            }
        }
    }
}
