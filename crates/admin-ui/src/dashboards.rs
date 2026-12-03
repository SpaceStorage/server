//! Dashboards — `023` T218 (`FR-OS-1612`).
//!
//! A grid of panels, each bound to a saved visualization by document id, with a
//! global time range, a global filter, a refresh interval and view/edit modes.
//! The dashboard document is persisted through the document API
//! (`PUT|GET /{index}/_doc/{id}` and `POST /{index}/_search`), which is a real
//! endpoint: this build has no saved-objects service, and the page says so.

use crate::ui_components::{panel, select_field, skeleton, text_field};
use maud::{html, Markup};

/// `/ui/dashboards`.
pub fn os_dashboards_panel() -> Markup {
    html! {
        div class="ss-stack" id="os-dashboards" {
            section class="ss-panel" id="os-dash-panel" aria-labelledby="os-dash-title" {
                div class="ss-panel-head" {
                    h2 id="os-dash-title" { "Dashboards" }
                    p class="ss-fresh" id="os-dash-fresh" role="status" aria-live="polite" { "no dashboard loaded" }
                }
                p class="hint" {
                    "A dashboard is a JSON document in an index you name, read and written with "
                    code { "GET|PUT /{index}/_doc/{id}" }
                    ". Panels fetch a saved visualization by id and run its real aggregation. "
                    "The global range is applied to "
                    code { "date_histogram" }
                    " panels as epoch milliseconds, and only to them; any other panel ignores it."
                }
                div class="row" {
                    (text_field("os-dash-id", "Dashboard id", "", None))
                    (text_field("os-dash-index", "Save index", "ss-dashboards", None))
                    button type="button" class="secondary" id="os-dash-load" { "Load" }
                    button type="button" class="secondary" id="os-dash-list" { "List saved" }
                    button type="button" class="secondary" id="os-dash-create-index" { "Create save index" }
                    button type="button" id="os-dash-save" { "Save" }
                    button type="button" class="secondary" id="os-dash-new" { "New" }
                }
                div class="row" {
                    (text_field("os-dash-from", "From", "now-7d", None))
                    (text_field("os-dash-to", "To", "now", None))
                    (text_field("os-dash-filter-field", "Filter field", "", None))
                    (text_field("os-dash-filter-value", "Filter value", "", None))
                    (select_field(
                        "os-dash-refresh",
                        "Refresh",
                        &[("0", "off"), ("10", "10 s"), ("30", "30 s"), ("60", "60 s"), ("300", "5 min")],
                    ))
                }
                div class="row" {
                    button type="button" class="secondary" id="os-dash-mode" aria-pressed="false" { "Edit mode" }
                    (text_field("os-dash-panel-id", "Saved visualization id to add", "", None))
                    (text_field("os-dash-vis-index", "Visualization index", "ss-visualizations", None))
                    button type="button" class="secondary" id="os-dash-add-panel" { "Add panel" }
                    button type="button" class="secondary" id="os-dash-refresh-now" { "Refresh panels" }
                }
                div class="ss-error" id="os-dash-error" role="alert" hidden {}
            }
            (panel("os-dash-grid-panel", "Panels", html! {
                p class="hint" {
                    "Every panel runs its saved visualization against the global time range and filter; "
                    "a refused aggregation is printed inside that panel."
                }
                div class="ss-dash-grid" id="os-dash-grid" { (skeleton("os-dash-grid-skeleton", 3)) }
            }))
            (panel("os-dash-saved", "Saved dashboards", html! {
                div id="os-dash-saved-body" { (skeleton("os-dash-saved-skeleton", 2)) }
            }))
        }
    }
}
