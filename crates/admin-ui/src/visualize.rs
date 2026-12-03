//! Visualizations — `023` T217 (`FR-OS-1611`).
//!
//! Bar, line, area, pie, table, metric and gauge drawn from a real aggregation
//! response. The builder is explicit: it shows the `_search` body it will run,
//! the response is the server's, and every chart has a table twin in the same
//! region (`FR-OS-1617`). Only the aggregation families the engine implements
//! are offered (`OS-D7-001` is `partial`); a refused aggregation is printed with
//! the server's own `error.type`/`reason`.
//!
//! Saved visualizations are documents written through the document API into an
//! index the operator names, because this build has no saved-objects service.

use crate::ui_components::{panel, select_field, skeleton, text_field};
use maud::{html, Markup};

/// `/ui/visualize`.
pub fn os_visualize_panel() -> Markup {
    html! {
        div class="ss-stack" id="os-visualize" {
            section class="ss-panel" id="os-vis-panel" aria-labelledby="os-vis-title" {
                div class="ss-panel-head" {
                    h2 id="os-vis-title" { "Visualize" }
                    p class="ss-fresh" id="os-vis-fresh" role="status" aria-live="polite" { "not run yet" }
                }
                p class="hint" {
                    "Build one bucket and one metric; the page shows the exact "
                    code { "_search" }
                    " body, runs it, and draws the real buckets. The table twin holds the same numbers."
                }
                div class="row" {
                    label class="ss-field" for="os-vis-index" {
                        span { "Index, alias or data stream" }
                        select class="ss-select" id="os-vis-index" {
                            option value="" { "loading targets…" }
                        }
                    }
                    (select_field(
                        "os-vis-type",
                        "Chart",
                        &[
                            ("bar", "Bar"),
                            ("line", "Line"),
                            ("area", "Area"),
                            ("pie", "Pie"),
                            ("metric", "Metric"),
                            ("gauge", "Gauge"),
                            ("table", "Table"),
                        ],
                    ))
                }
                div class="row" {
                    (select_field(
                        "os-vis-bucket",
                        "Bucket",
                        &[
                            ("terms", "terms"),
                            ("date_histogram", "date_histogram"),
                            ("histogram", "histogram"),
                        ],
                    ))
                    (text_field("os-vis-bucket-field", "Bucket field", "", Some("a keyword or date field")))
                    (text_field("os-vis-bucket-arg", "Size / interval / interval", "10", None))
                    (select_field(
                        "os-vis-metric",
                        "Metric",
                        &[
                            ("count", "count (doc_count)"),
                            ("value_count", "value_count"),
                            ("avg", "avg"),
                            ("min", "min"),
                            ("max", "max"),
                            ("sum", "sum"),
                        ],
                    ))
                    (text_field("os-vis-metric-field", "Metric field", "", Some("required except for count")))
                    (text_field("os-vis-max", "Gauge max", "100", Some("only used by the gauge")))
                }
                div class="row" {
                    button type="button" id="os-vis-run" { "Run" }
                    button type="button" class="secondary" id="os-vis-save" { "Save visualization" }
                    button type="button" class="secondary" id="os-vis-create-index" { "Create save index" }
                    (text_field("os-vis-save-id", "Save as id", "", Some("a document id in the save index")))
                    (text_field("os-vis-save-index", "Save index", "ss-visualizations", None))
                }
                div class="ss-error" id="os-vis-error" role="alert" hidden {}
            }
            (panel("os-vis-request", "Emitted _search", html! {
                p class="hint" { "This is the request Run sends, unchanged." }
                pre class="ss-json" id="os-vis-request-body" { "—" }
            }))
            (panel("os-vis-result", "Chart", html! {
                div id="os-vis-chart-body" { (skeleton("os-vis-chart-skeleton", 3)) }
                div id="os-vis-metric-body" {}
            }))
            (panel("os-vis-saved", "Saved visualizations", html! {
                p class="hint" { "Read with " code { "_search" } " over the save index; each row binds a dashboard panel." }
                div id="os-vis-saved-body" { (skeleton("os-vis-saved-skeleton", 2)) }
            }))
        }
    }
}
