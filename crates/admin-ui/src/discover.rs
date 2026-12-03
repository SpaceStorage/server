//! Discover — `023` T216 (`FR-OS-1610`).
//!
//! Field list from `_field_caps`, a filter bar that emits real Query DSL, a
//! time range plus `date_histogram`, a results table with expandable `_source`
//! and saved searches. The filter rows are built by `search-ui.js` from the real
//! capabilities, and the emitted DSL is shown before it runs (`FR-OS-1615`).

use crate::ui_components::{panel, select_field, skeleton, text_field};
use maud::{html, Markup};

/// `/ui/discover`.
pub fn os_discover_panel() -> Markup {
    html! {
        div class="ss-stack" id="os-discover" {
            section class="ss-panel" id="os-disc-panel" aria-labelledby="os-disc-title" {
                div class="ss-panel-head" {
                    h2 id="os-disc-title" { "Discover" }
                    p class="ss-fresh" id="os-disc-fresh" role="status" aria-live="polite" { "not loaded yet" }
                }
                p class="hint" {
                    "Fields and types come from "
                    code { "_field_caps" }
                    "; the histogram and the table come from one "
                    code { "_search" }
                    " per refresh, using the DSL shown below. The engine compares a date field "
                    "against epoch milliseconds, so this page resolves "
                    code { "now-7d" }
                    " and any ISO-8601 bound to a number and the emitted DSL shows it."
                }
                div class="row" {
                    label class="ss-field" for="os-disc-index" {
                        span { "Index, alias or data stream" }
                        select class="ss-select" id="os-disc-index" {
                            option value="" { "loading targets…" }
                        }
                    }
                    (select_field(
                        "os-disc-time-field",
                        "Time field",
                        &[("", "no time filter")],
                    ))
                    (select_field(
                        "os-disc-interval",
                        "Histogram interval",
                        &[("auto", "auto"), ("1m", "1m"), ("1h", "1h"), ("1d", "1d"), ("30d", "30d")],
                    ))
                    button type="button" class="secondary" id="os-disc-refresh" { "Refresh" }
                    button type="button" class="secondary" id="os-pause" aria-pressed="false" { "Pause refresh" }
                }
                div class="row" {
                    (text_field("os-disc-from", "From (ISO-8601 or now-1d)", "now-7d", None))
                    (text_field("os-disc-to", "To (ISO-8601 or now)", "now", None))
                    (text_field("os-disc-size", "Rows", "25", None))
                }
                div class="row" {
                    button type="button" class="secondary" id="os-disc-add-filter" { "Add filter" }
                    button type="button" class="secondary" id="os-disc-clear-filters" { "Clear filters" }
                    button type="button" class="secondary" id="os-disc-save-search" { "Save search" }
                }
                div id="os-disc-filters" {}
                div class="ss-error" id="os-disc-error" role="alert" hidden {}
            }
            (panel("os-disc-dsl", "Emitted Query DSL", html! {
                p class="hint" { "Every filter row and the time range become this body; nothing is added later." }
                pre class="ss-json" id="os-disc-dsl-body" { "—" }
            }))
            (panel("os-disc-histogram", "Documents over time", html! {
                p class="hint" { "A real " code { "date_histogram" } " over the selected time field." }
                div id="os-disc-histogram-body" {}
            }))
            section class="ss-panel" id="os-disc-fields-panel" aria-labelledby="os-disc-fields-title" {
                div class="ss-panel-head" {
                    h2 id="os-disc-fields-title" { "Fields" }
                    p class="ss-fresh" id="os-disc-fields-fresh" role="status" aria-live="polite" { "not loaded yet" }
                }
                div class="row" {
                    (text_field("os-disc-fields-q", "Filter fields", "", None))
                }
                div id="os-disc-fields-body" data-ss-scroll="1" { (skeleton("os-disc-fields-skeleton", 4)) }
            }
            (panel("os-disc-results", "Results", html! {
                div id="os-disc-total" {}
                div id="os-disc-results-body" data-ss-scroll="1" { (skeleton("os-disc-results-skeleton", 4)) }
            }))
            (panel("os-disc-saved", "Saved searches (this browser)", html! {
                p class="hint" { "The index, filters and time range are kept in this browser only." }
                div id="os-disc-saved-body" {}
            }))
        }
    }
}
