//! Shard explorer — `023` T213 (`FR-OS-1606`).
//!
//! The table is real: `_cat/shards?format=json` for state/size/docs/node and
//! `_cluster/health?level=shards` plus `_cluster/state` for the routing picture.
//!
//! **Reroute.** `POST /_cluster/reroute` is served from the real `010`
//! placement decision: `allocate_empty_primary` is applied, while a command this
//! single-node build cannot perform is named by the server. The preview button
//! issues the real dry run; the server's `error.type`/`reason` is printed
//! verbatim and apply stays disabled until a preview is accepted
//! (`FR-OS-1616`).

use crate::ui_components::{dialog, json_editor, panel, skeleton, text_field};
use maud::{html, Markup};

/// The shard table (`/ui/shards`).
pub fn os_shards_panel() -> Markup {
    html! {
        div class="ss-stack" id="os-shards" {
            section class="ss-panel" id="os-shards-panel" aria-labelledby="os-shards-title" {
                div class="ss-panel-head" {
                    h2 id="os-shards-title" { "Shards" }
                    p class="ss-fresh" id="os-shards-fresh" role="status" aria-live="polite" { "not loaded yet" }
                }
                p class="hint" {
                    "State, size, document count and node per shard, from "
                    code { "_cat/shards?format=json" }
                    "; unassigned shards are explained from "
                    code { "_cluster/health?level=shards" }
                    " and "
                    code { "_cluster/state" }
                    "."
                }
                div class="row" {
                    (text_field("os-shards-q", "Filter by index or node", "", None))
                    label class="ss-field" for="os-shards-state" {
                        span { "State" }
                        select class="ss-select" id="os-shards-state" {
                            option value="" { "any" }
                            option value="STARTED" { "STARTED" }
                            option value="RELOCATING" { "RELOCATING" }
                            option value="INITIALIZING" { "INITIALIZING" }
                            option value="UNASSIGNED" { "UNASSIGNED" }
                        }
                    }
                    button type="button" class="secondary" id="os-shards-refresh" { "Refresh" }
                    button type="button" class="secondary" id="os-pause" aria-pressed="false" { "Pause refresh" }
                }
                div class="ss-error" id="os-shards-error" role="alert" hidden {}
                div id="os-shards-body" data-ss-scroll="1" { (skeleton("os-shards-skeleton", 5)) }
            }
            (panel("os-shards-unassigned", "Unassigned shards", html! {
                p class="hint" {
                    "Every unassigned shard is listed with the reason the cluster reports for it. "
                    "An empty list means the cluster assigns every shard."
                }
                div id="os-shards-unassigned-body" { (skeleton("os-shards-unassigned-skeleton", 2)) }
            }))
            (panel("os-shards-reroute", "Reroute", html! {
                p class="hint" {
                    "The preview sends "
                    code { "POST /_cluster/reroute?dry_run=true" }
                    " with the commands below. "
                    code { "allocate_empty_primary" }
                    " is applied for real; a command this single-node build cannot perform is a "
                    "named refusal, and Apply stays disabled."
                }
                (json_editor(
                    "os-reroute-body",
                    "Reroute commands",
                    "{\n  \"commands\": []\n}"
                ))
                div class="row" {
                    button type="button" class="secondary" id="os-reroute-preview" { "Preview (dry run)" }
                    button type="button" id="os-reroute-apply" disabled aria-describedby="os-reroute-reason" { "Apply reroute" }
                }
                p class="ss-hint" id="os-reroute-reason" { "Preview first: the server reports each command's decision." }
                div class="ss-error" id="os-reroute-error" role="alert" hidden {}
                div id="os-reroute-preview-body" {}
            }))
            (dialog(
                "os-reroute-dialog",
                "Apply these reroute commands?",
                html! {
                    p { "The server accepted the dry run. Applying reroute changes shard placement immediately." }
                    div class="row" {
                        button type="button" class="danger" id="os-reroute-confirm" { "Apply reroute" }
                        button type="button" class="secondary" data-ss-close="os-reroute-dialog" { "Cancel" }
                    }
                }
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_is_disabled_until_the_server_answers() {
        let markup = os_shards_panel().into_string();
        assert!(markup.contains("id=\"os-reroute-apply\" disabled"));
        assert!(markup.contains("aria-describedby=\"os-reroute-reason\""));
        assert!(markup.contains("dry_run=true"));
    }
}
