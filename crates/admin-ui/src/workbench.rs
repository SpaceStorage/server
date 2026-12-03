//! Search workbench — `023` T215 (`FR-OS-1609`).
//!
//! DSL, SQL and PPL editors. A run sends exactly the body shown in the emitted
//! preview: `POST /{target}/_search`, `POST /_plugins/_sql` or
//! `POST /_plugins/_ppl`. Validation is a real `_explain` call, so the plan you
//! see is the plan the server will execute. `profile` is not implemented
//! (`OS-D6-047`); the checkbox sends it and the page prints the server's
//! refusal instead of a profile panel (`FR-OS-1616`).

use crate::ui_components::{checkbox_field, panel, select_field, skeleton};
use maud::{html, Markup};

/// `/ui/search` — the workbench.
pub fn os_workbench_panel() -> Markup {
    html! {
        div class="ss-stack" id="os-workbench" {
            section class="ss-panel" id="os-workbench-panel" aria-labelledby="os-workbench-title" {
                div class="ss-panel-head" {
                    h2 id="os-workbench-title" { "Search workbench" }
                    p class="ss-fresh" id="os-workbench-fresh" role="status" aria-live="polite" { "not executed yet" }
                }
                p class="hint" {
                    "The editor is sent unchanged. DSL runs against a selected index, alias or "
                    "data stream; SQL and PPL go to their own endpoints. Validate sends a real "
                    code { "_search" }
                    " for DSL — there is no DSL "
                    code { "_explain" }
                    " — and "
                    code { "_explain" }
                    " for SQL and PPL, which returns the DSL the statement lowers onto."
                }
                div class="row" {
                    label class="ss-field" for="os-wb-target" {
                        span { "Target" }
                        select class="ss-select" id="os-wb-target" {
                            option value="" { "loading targets…" }
                        }
                    }
                    (select_field(
                        "os-wb-language",
                        "Language",
                        &[("dsl", "DSL (_search)"), ("sql", "SQL (_plugins/_sql)"), ("ppl", "PPL (_plugins/_ppl)")],
                    ))
                }
                div class="ss-field" {
                    label for="os-wb-body" { "Query body" }
                    textarea class="ss-code" id="os-wb-body" rows="12" spellcheck="false"
                        aria-describedby="os-wb-body-status" {
                        "{\n  \"query\": { \"match_all\": {} },\n  \"size\": 10\n}"
                    }
                    p class="ss-code-status" id="os-wb-body-status" role="status" aria-live="polite" {
                        "valid JSON checked on submit"
                    }
                }
                (checkbox_field("os-wb-profile", "Request profile (the server refuses it)", false))
                div class="row" {
                    button type="button" id="os-wb-run" { "Run" }
                    button type="button" class="secondary" id="os-wb-validate" { "Validate (server)" }
                    button type="button" class="secondary" id="os-wb-curl" { "Copy as curl" }
                    button type="button" class="secondary" id="os-wb-save" { "Save query" }
                    button type="button" class="secondary" id="os-wb-history-clear" { "Clear history" }
                }
                div class="ss-error" id="os-wb-error" role="alert" hidden {}
                div class="ss-field" {
                    label for="os-wb-curl-text" { "curl for the request that ran" }
                    textarea class="ss-code" id="os-wb-curl-text" rows="4" readonly spellcheck="false"
                        aria-describedby="os-wb-curl-note" {}
                    p class="ss-code-status" id="os-wb-curl-note" { "appears after a run" }
                }
            }
            (panel("os-wb-emitted", "Emitted request", html! {
                p class="hint" { "This is the method, path and body the next Run will send." }
                pre class="ss-json" id="os-wb-emitted-body" { "—" }
            }))
            (panel("os-wb-results", "Results", html! {
                div id="os-wb-summary" { (skeleton("os-wb-summary-skeleton", 2)) }
                div id="os-wb-hits" data-ss-scroll="1" {}
                div id="os-wb-aggs" data-ss-scroll="1" {}
                div id="os-wb-explain" {}
                div class="row" {
                    button type="button" class="secondary" id="os-wb-next" hidden { "Next page" }
                }
            }))
            div class="ss-stack--split" {
                (panel("os-wb-history", "History (this browser)", html! {
                    p class="hint" { "The last ten executed requests, kept in this browser only." }
                    div id="os-wb-history-body" {}
                }))
                (panel("os-wb-saved", "Saved queries (this browser)", html! {
                    p class="hint" { "Named requests kept in this browser only; Copy as curl exports one." }
                    div id="os-wb-saved-body" {}
                }))
            }
        }
    }
}
