//! Index explorer — `023` T212 (`FR-OS-1605`).
//!
//! Markup only: every value, and every action, is produced by `search-ui.js`
//! against the OpenSearch routes the handler already serves —
//! `_cat/indices`, `GET /{index}`, `/{index}/_stats`, `/{index}/_segments`,
//! `PUT /{index}`, `DELETE /{index}`, `POST /{index}/_close|_open|_refresh|_flush|_forcemerge`.
//! No number is pre-rendered here (`FR-OS-1615`).

use crate::ui_components::{dialog, drawer, json_editor, panel, skeleton, text_field};
use maud::{html, Markup};

/// The index list (`/ui/indices`).
pub fn os_indices_panel() -> Markup {
    html! {
        div class="ss-stack" id="os-indices" {
            section class="ss-panel" id="os-indices-panel" aria-labelledby="os-indices-title" {
                div class="ss-panel-head" {
                    h2 id="os-indices-title" { "Indices" }
                    p class="ss-fresh" id="os-indices-fresh" role="status" aria-live="polite" { "not loaded yet" }
                }
                p class="hint" {
                    "Health, document counts, store size and shard counts from "
                    code { "_cat/indices?format=json" }
                    "."
                }
                div class="row" {
                    (text_field("os-indices-q", "Filter by index name", "", None))
                    button type="button" class="secondary" id="os-indices-refresh" { "Refresh" }
                    button type="button" class="secondary" id="os-pause" aria-pressed="false" { "Pause refresh" }
                    button type="button" id="os-indices-create-open" { "Create index" }
                }
                (crate::ui_components::checkbox_field("os-density", "Compact rows", false))
                div class="ss-error" id="os-indices-error" role="alert" hidden {}
                div id="os-indices-body" data-ss-scroll="1" { (skeleton("os-indices-skeleton", 5)) }
            }
            (create_drawer())
        }
    }
}

fn create_drawer() -> Markup {
    drawer(
        "os-create-drawer",
        "Create index",
        html! {
            p class="hint" {
                "Sent as "
                code { "PUT /{index}" }
                ". This build serves exactly one shard per index; "
                code { "number_of_shards" }
                " greater than 1 is refused by the server with its own reason."
            }
            (text_field("os-create-name", "Index name", "", Some("lowercase, no spaces")))
            (json_editor(
                "os-create-body",
                "Settings, mappings and aliases",
                "{\n  \"settings\": { \"number_of_shards\": 1 },\n  \"mappings\": {},\n  \"aliases\": {}\n}"
            ))
            div class="row" {
                button type="button" id="os-create-submit" { "Create" }
                button type="button" class="secondary" data-ss-close="os-create-drawer" { "Cancel" }
            }
            div class="ss-error" id="os-create-error" role="alert" hidden {}
        },
    )
}

/// One index detail (`/ui/indices/{name}`).
pub fn os_index_detail_panel(name: &str) -> Markup {
    html! {
        div class="ss-stack" id="os-index-detail" data-index-name=(name) {
            section class="ss-panel" id="os-index-panel" aria-labelledby="os-index-title" {
                div class="ss-panel-head" {
                    h2 id="os-index-title" { (name) }
                    p class="ss-fresh" id="os-index-fresh" role="status" aria-live="polite" { "not loaded yet" }
                }
                div class="row" {
                    button type="button" class="secondary" id="os-index-refresh" { "Refresh" }
                    button type="button" class="secondary" id="os-pause" aria-pressed="false" { "Pause refresh" }
                    button type="button" class="secondary" id="os-index-close" { "Close index" }
                    button type="button" class="secondary" id="os-index-open" { "Open index" }
                }
                div class="row" {
                    button type="button" class="secondary" id="os-index-refresh-index" { "Refresh shards" }
                    button type="button" class="secondary" id="os-index-flush" { "Flush" }
                    button type="button" class="secondary" id="os-index-forcemerge" { "Force-merge" }
                    button type="button" class="danger" id="os-index-delete" { "Delete index" }
                }
                div class="ss-error" id="os-index-error" role="alert" hidden {}
            }
            (panel("os-index-health", "Health and counts", html! {
                div id="os-index-health-body" { (skeleton("os-index-health-skeleton", 3)) }
            }))
            (panel("os-index-settings", "Settings", html! {
                div id="os-index-settings-body" data-ss-scroll="1" { (skeleton("os-index-settings-skeleton", 3)) }
            }))
            (panel("os-index-mappings", "Mappings", html! {
                div id="os-index-mappings-body" data-ss-scroll="1" { (skeleton("os-index-mappings-skeleton", 3)) }
            }))
            (panel("os-index-aliases", "Aliases", html! {
                div id="os-index-aliases-body" { (skeleton("os-index-aliases-skeleton", 2)) }
            }))
            (panel("os-index-stats", "Stats", html! {
                div id="os-index-stats-body" data-ss-scroll="1" { (skeleton("os-index-stats-skeleton", 3)) }
            }))
            (panel("os-index-segments", "Segments", html! {
                div id="os-index-segments-body" data-ss-scroll="1" { (skeleton("os-index-segments-skeleton", 3)) }
            }))
            p { a href="/ui/indices" { "Back to the index list" } }
            (dialog(
                "os-index-delete-dialog",
                "Delete this index?",
                html! {
                    p {
                        "Deleting "
                        strong { (name) }
                        " removes its documents and segments. This cannot be undone."
                    }
                    div class="row" {
                        button type="button" class="danger" id="os-index-delete-confirm" { "Delete index" }
                        button type="button" class="secondary" data-ss-close="os-index-delete-dialog" { "Cancel" }
                    }
                }
            ))
            (dialog(
                "os-index-forcemerge-dialog",
                "Force-merge this index?",
                html! {
                    p {
                        "Force-merge rewrites every segment of "
                        strong { (name) }
                        " and can run for a long time. The request keeps its parameters visible below."
                    }
                    (text_field("os-index-forcemerge-segments", "max_num_segments", "1", None))
                    div class="row" {
                        button type="button" id="os-index-forcemerge-confirm" { "Force-merge" }
                        button type="button" class="secondary" data-ss-close="os-index-forcemerge-dialog" { "Cancel" }
                    }
                }
            ))
        }
    }
}

/// Deep link for one index.
pub fn os_index_href(name: &str) -> String {
    format!("/ui/indices/{}", url_encode(name))
}

/// Decode a `%XX` path segment back to the index name the router expects.
pub fn url_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = &value[index + 1..index + 3];
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Percent-encode a path segment (index names may carry `:` or `+`).
pub fn url_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_href_encodes_reserved_characters() {
        assert_eq!(os_index_href("logs-2026.12"), "/ui/indices/logs-2026.12");
        assert_eq!(os_index_href("a:b c"), "/ui/indices/a%3Ab%20c");
    }

    #[test]
    fn href_round_trips_through_decode() {
        for name in ["logs-2026.12", "a:b c", "orders"] {
            let encoded = os_index_href(name);
            let tail = encoded.trim_start_matches("/ui/indices/");
            assert_eq!(url_decode(tail), name);
        }
    }

    #[test]
    fn detail_panel_names_the_index_it_acts_on() {
        let markup = os_index_detail_panel("orders").into_string();
        assert!(markup.contains("data-index-name=\"orders\""));
        assert!(markup.contains("id=\"os-index-delete-dialog\""));
        assert!(markup.contains("id=\"os-create-drawer\"") == false);
    }
}
