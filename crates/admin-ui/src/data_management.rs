//! Data management — `023` T214 (`FR-OS-1608`).
//!
//! Templates, aliases, data streams with generations, ISM/ILM policies with a
//! state/step view, rollover, retention and ingest pipelines with a simulate
//! editor. Every value and every action comes from `assets/search-ui.js`
//! against a route `crates/handler-elasticsearch` already serves:
//! `_index_template`, `_component_template`, `_cat/aliases`, `_alias`,
//! `_data_stream`, `{index}/_rollover`, `_plugins/_ism/*`, `_ilm/*`,
//! `_ingest/pipeline*`. Nothing is pre-rendered here (`FR-OS-1615`).

use crate::ui_components::{
    checkbox_field, dialog, drawer, json_editor, panel, select_field, skeleton, text_field,
};
use maud::{html, Markup};

/// `/ui/data-streams` — data streams, templates, aliases and lifecycle.
pub fn os_data_streams_panel() -> Markup {
    html! {
        div class="ss-stack" id="os-data-streams" {
            section class="ss-panel" id="os-streams-panel" aria-labelledby="os-streams-title" {
                div class="ss-panel-head" {
                    h2 id="os-streams-title" { "Data streams" }
                    p class="ss-fresh" id="os-streams-fresh" role="status" aria-live="polite" { "not loaded yet" }
                }
                p class="hint" {
                    "Name, generation, status and backing indices from "
                    code { "GET /_data_stream" }
                    ". "
                    code { "GET /_data_stream/{name}/_stats" }
                    " reports the same generation with the real backing-index count, store size "
                    "and lifecycle state, and "
                    code { "POST /_data_stream/{name}/_rollover" }
                    " is the stream-name rollover below. A stream with more than one backing "
                    "index is refused for search and write, so this page acts on the current "
                    "write index."
                }
                div class="row" {
                    (text_field("os-streams-q", "Filter by stream name", "", None))
                    button type="button" class="secondary" id="os-streams-refresh" { "Refresh" }
                    button type="button" class="secondary" id="os-pause" aria-pressed="false" { "Pause refresh" }
                    button type="button" id="os-stream-create-open" { "Create data stream" }
                    button type="button" class="secondary" id="os-stream-delete-open" { "Delete data stream" }
                }
                (checkbox_field("os-stream-density", "Compact rows", false))
                div class="ss-error" id="os-streams-error" role="alert" hidden {}
                div id="os-streams-body" data-ss-scroll="1" { (skeleton("os-streams-skeleton", 4)) }
            }
            (section_split_templates())
            (panel("os-aliases", "Aliases", html! {
                p class="hint" {
                    "Every alias and the index it points at, from "
                    code { "_cat/aliases?format=json" }
                    ". Creating or deleting one calls "
                    code { "PUT|DELETE /{index}/_alias/{name}" }
                    "."
                }
                div class="row" {
                    button type="button" class="secondary" id="os-aliases-refresh" { "Refresh" }
                    button type="button" id="os-alias-create-open" { "Create alias" }
                }
                div class="ss-error" id="os-aliases-error" role="alert" hidden {}
                div id="os-aliases-body" data-ss-scroll="1" { (skeleton("os-aliases-skeleton", 3)) }
            }))
            (panel("os-lifecycle", "Lifecycle policies (ISM / ILM)", html! {
                p class="hint" {
                    "Policies from "
                    code { "_plugins/_ism/policies" }
                    " and "
                    code { "_ilm/policy" }
                    ", with the state, action and step each managed index reports in "
                    code { "_plugins/_ism/explain" }
                    " and "
                    code { "_ilm/explain" }
                    ". "
                    code { "POST /_ilm/stop" }
                    " pauses the executor and "
                    code { "POST /_ilm/start" }
                    " resumes it; the mode the server records is what "
                    code { "_ilm/status" }
                    " shows here."
                }
                div class="row" {
                    button type="button" class="secondary" id="os-lifecycle-refresh" { "Refresh" }
                    button type="button" id="os-policy-create-open" { "Create policy" }
                }
                div class="ss-error" id="os-lifecycle-error" role="alert" hidden {}
                div id="os-policy-list" { (skeleton("os-policy-skeleton", 2)) }
                h3 { "Managed indices" }
                div id="os-policy-explain" data-ss-scroll="1" { (skeleton("os-policy-explain-skeleton", 3)) }
                div class="row" {
                    (text_field("os-policy-attach-index", "Index or write index", "", None))
                    (text_field("os-policy-attach-id", "Policy id", "", None))
                    button type="button" class="secondary" id="os-policy-attach" { "Attach (ISM)" }
                    button type="button" class="secondary" id="os-policy-detach" { "Remove (ISM)" }
                }
                p class="hint" {
                    code { "POST /_plugins/_ism/_retry" }
                    " discards the recorded unfinished step for a managed index and runs it "
                    "again at once, so a fixed condition is picked up without waiting for the "
                    "next tick."
                }
            }))
            (panel("os-rollover", "Rollover", html! {
                p class="hint" {
                    "Calls "
                    code { "POST /{index}/_rollover" }
                    " (or "
                    code { "POST /_data_stream/{name}/_rollover" }
                    " for a data stream) with the conditions below. The response is the server's "
                    "own: new index, old index and whether it rolled."
                }
                div class="row" {
                    (text_field("os-rollover-target", "Data stream or alias", "", Some("e.g. logs")))
                    (text_field("os-rollover-new-index", "New index (optional)", "", None))
                }
                (json_editor(
                    "os-rollover-conditions",
                    "Rollover conditions",
                    "{\n  \"max_docs\": 1000,\n  \"max_age\": \"7d\"\n}"
                ))
                div class="row" {
                    button type="button" class="secondary" id="os-rollover-dry-run" { "Dry run" }
                    button type="button" id="os-rollover-run" { "Roll over" }
                }
                div class="ss-error" id="os-rollover-error" role="alert" hidden {}
                div id="os-rollover-body" {}
            }))
            (stream_drawers())
        }
    }
}

/// `/ui/ingest` — pipeline list and simulate editor.
pub fn os_ingest_panel() -> Markup {
    html! {
        div class="ss-stack" id="os-ingest" {
            section class="ss-panel" id="os-ingest-panel" aria-labelledby="os-ingest-title" {
                div class="ss-panel-head" {
                    h2 id="os-ingest-title" { "Ingest pipelines" }
                    p class="ss-fresh" id="os-ingest-fresh" role="status" aria-live="polite" { "not loaded yet" }
                }
                p class="hint" {
                    "Definitions from "
                    code { "GET /_ingest/pipeline" }
                    ". The editor writes "
                    code { "PUT /_ingest/pipeline/{id}" }
                    " and the server validates every processor name."
                }
                div class="row" {
                    button type="button" class="secondary" id="os-ingest-refresh" { "Refresh" }
                    button type="button" id="os-pipeline-create-open" { "New pipeline" }
                }
                div class="ss-error" id="os-ingest-error" role="alert" hidden {}
                div id="os-pipeline-list" data-ss-scroll="1" { (skeleton("os-pipeline-skeleton", 4)) }
            }
            (panel("os-simulate", "Simulate", html! {
                p class="hint" {
                    "Runs the same executor a write uses. A stored pipeline is sent to "
                    code { "POST /_ingest/pipeline/{id}/_simulate" }
                    "; an inline pipeline to "
                    code { "POST /_ingest/pipeline/_simulate" }
                    "."
                }
                div class="row" {
                    (text_field("os-simulate-id", "Stored pipeline id", "", Some("leave empty to simulate the inline pipeline below")))
                    (checkbox_field("os-simulate-verbose", "Verbose (per-processor output)", false))
                }
                (json_editor("os-simulate-inline", "Inline pipeline", "{\n  \"processors\": []\n}"))
                (json_editor(
                    "os-simulate-docs",
                    "Documents",
                    "{\n  \"docs\": [\n    { \"_index\": \"orders\", \"_id\": \"1\", \"_source\": { \"message\": \"hello\" } }\n  ]\n}"
                ))
                div class="row" {
                    button type="button" id="os-simulate-run" { "Simulate" }
                }
                div class="ss-error" id="os-simulate-error" role="alert" hidden {}
                div id="os-simulate-body" data-ss-scroll="1" {}
            }))
            (panel("os-ingest-nodes", "Ingest-capable nodes", html! {
                p class="hint" { "From " code { "GET /_nodes/ingest" } "." }
                div class="row" {
                    button type="button" class="secondary" id="os-ingest-nodes-refresh" { "Refresh" }
                }
                div id="os-ingest-nodes-body" { (skeleton("os-ingest-nodes-skeleton", 2)) }
            }))
            (ingest_drawers())
        }
    }
}

fn section_split_templates() -> Markup {
    html! {
        div class="ss-stack--split" {
            (panel("os-templates", "Index templates", html! {
                p class="hint" {
                    "Composable templates from "
                    code { "GET /_index_template" }
                    "; composition and priority are resolved by the server when an index is "
                    "created, and the detail drawer shows the stored body verbatim."
                }
                div class="row" {
                    button type="button" class="secondary" id="os-templates-refresh" { "Refresh" }
                    button type="button" id="os-template-create-open" { "New template" }
                }
                div class="ss-error" id="os-templates-error" role="alert" hidden {}
                div id="os-templates-body" data-ss-scroll="1" { (skeleton("os-templates-skeleton", 3)) }
            }))
            (panel("os-components", "Component templates", html! {
                p class="hint" {
                    "From "
                    code { "GET /_component_template" }
                    ". A template references these by name in "
                    code { "composed_of" }
                    "."
                }
                div class="row" {
                    button type="button" class="secondary" id="os-components-refresh" { "Refresh" }
                    button type="button" id="os-component-create-open" { "New component" }
                }
                div class="ss-error" id="os-components-error" role="alert" hidden {}
                div id="os-components-body" data-ss-scroll="1" { (skeleton("os-components-skeleton", 3)) }
            }))
        }
    }
}

fn stream_drawers() -> Markup {
    html! {
        (drawer(
            "os-stream-create-drawer",
            "Create data stream",
            html! {
                p class="hint" {
                    "A data stream needs a composable index template that sets "
                    code { "data_stream: {}" }
                    ". Fill both fields below and this page writes "
                    code { "PUT /_index_template/{name}" }
                    " first, then "
                    code { "PUT /_data_stream/{name}" }
                    ". Leaving them empty sends only the stream call and shows the server's own refusal."
                }
                (text_field("os-stream-create-name", "Data stream name", "", Some("e.g. logs-app")))
                (text_field("os-stream-create-template", "Index template name (optional)", "", Some("e.g. logs-template")))
                (text_field("os-stream-create-pattern", "Index pattern (optional)", "", Some("e.g. logs-*")))
                div class="row" {
                    button type="button" id="os-stream-create-submit" { "Create" }
                    button type="button" class="secondary" data-ss-close="os-stream-create-drawer" { "Cancel" }
                }
                div class="ss-error" id="os-stream-create-error" role="alert" hidden {}
            },
        ))
        (dialog(
            "os-stream-delete-dialog",
            "Delete this data stream?",
            html! {
                p { "Deleting a data stream removes it and its backing indices. This cannot be undone." }
                (text_field("os-stream-delete-name", "Data stream name", "", None))
                div class="row" {
                    button type="button" class="danger" id="os-stream-delete-confirm" { "Delete data stream" }
                    button type="button" class="secondary" data-ss-close="os-stream-delete-dialog" { "Cancel" }
                }
            },
        ))
        (drawer(
            "os-template-drawer",
            "Index template",
            html! {
                p class="hint" {
                    "Sent to "
                    code { "PUT /_index_template/{name}" }
                    ". The server composes components, applies priority and returns its own refusal."
                }
                (text_field("os-template-name", "Template name", "", None))
                (json_editor(
                    "os-template-body",
                    "Template body",
                    "{\n  \"index_patterns\": [\"logs-*\"],\n  \"priority\": 100,\n  \"template\": { \"settings\": { \"number_of_replicas\": 0 } }\n}"
                ))
                div class="row" {
                    button type="button" id="os-template-submit" { "Save template" }
                    button type="button" class="secondary" id="os-template-delete" { "Delete template" }
                    button type="button" class="secondary" data-ss-close="os-template-drawer" { "Cancel" }
                }
                div class="ss-error" id="os-template-error" role="alert" hidden {}
            },
        ))
        (drawer(
            "os-component-drawer",
            "Component template",
            html! {
                (text_field("os-component-name", "Component name", "", None))
                (json_editor(
                    "os-component-body",
                    "Component body",
                    "{\n  \"template\": { \"mappings\": { \"properties\": {} } }\n}"
                ))
                div class="row" {
                    button type="button" id="os-component-submit" { "Save component" }
                    button type="button" class="secondary" id="os-component-delete" { "Delete component" }
                    button type="button" class="secondary" data-ss-close="os-component-drawer" { "Cancel" }
                }
                div class="ss-error" id="os-component-error" role="alert" hidden {}
            },
        ))
        (drawer(
            "os-alias-drawer",
            "Create alias",
            html! {
                p class="hint" {
                    "Sent to "
                    code { "PUT /{index}/_alias/{name}" }
                    " with "
                    code { "is_write_index" }
                    " when chosen."
                }
                (text_field("os-alias-index", "Index", "", None))
                (text_field("os-alias-name", "Alias", "", None))
                (checkbox_field("os-alias-write-index", "is_write_index", false))
                div class="row" {
                    button type="button" id="os-alias-submit" { "Create alias" }
                    button type="button" class="secondary" data-ss-close="os-alias-drawer" { "Cancel" }
                }
                div class="ss-error" id="os-alias-error" role="alert" hidden {}
            },
        ))
        (dialog(
            "os-alias-delete-dialog",
            "Delete this alias?",
            html! {
                p { "The index keeps its documents; only the alias is removed." }
                (text_field("os-alias-delete-index", "Index", "", None))
                (text_field("os-alias-delete-name", "Alias", "", None))
                div class="row" {
                    button type="button" class="danger" id="os-alias-delete-confirm" { "Delete alias" }
                    button type="button" class="secondary" data-ss-close="os-alias-delete-dialog" { "Cancel" }
                }
                div class="ss-error" id="os-alias-delete-error" role="alert" hidden {}
            },
        ))
        (drawer(
            "os-policy-drawer",
            "Lifecycle policy",
            html! {
                p class="hint" {
                    "An ISM policy is written to "
                    code { "PUT /_plugins/_ism/policies/{id}" }
                    "; an ILM policy to "
                    code { "PUT /_ilm/policy/{name}" }
                    ". An unsupported action is refused by name at write time."
                }
                (text_field("os-policy-id", "Policy id", "", None))
                (select_field(
                    "os-policy-kind",
                    "Policy kind",
                    &[("ism", "ISM (_plugins/_ism)"), ("ilm", "ILM (_ilm)")],
                ))
                (json_editor(
                    "os-policy-body",
                    "Policy body",
                    "{\n  \"policy\": {\n    \"description\": \"hot to delete\",\n    \"default_state\": \"hot\",\n    \"states\": []\n  }\n}"
                ))
                div class="row" {
                    button type="button" id="os-policy-submit" { "Save policy" }
                    button type="button" class="secondary" id="os-policy-delete" { "Delete policy" }
                    button type="button" class="secondary" data-ss-close="os-policy-drawer" { "Cancel" }
                }
                div class="ss-error" id="os-policy-error" role="alert" hidden {}
            },
        ))
    }
}

fn ingest_drawers() -> Markup {
    html! {
        (drawer(
            "os-pipeline-drawer",
            "Ingest pipeline",
            html! {
                (text_field("os-pipeline-id", "Pipeline id", "", None))
                (json_editor(
                    "os-pipeline-body",
                    "Pipeline body",
                    "{\n  \"description\": \"example\",\n  \"processors\": [\n    { \"set\": { \"field\": \"tag\", \"value\": \"demo\" } }\n  ]\n}"
                ))
                div class="row" {
                    button type="button" id="os-pipeline-submit" { "Save pipeline" }
                    button type="button" class="secondary" id="os-pipeline-delete" { "Delete pipeline" }
                    button type="button" class="secondary" data-ss-close="os-pipeline-drawer" { "Cancel" }
                }
                div class="ss-error" id="os-pipeline-error" role="alert" hidden {}
            },
        ))
    }
}
