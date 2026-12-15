//! Cluster operations — `023` T219 (`FR-OS-1607`, `FR-OS-1613`).
//!
//! Two pages share this module because they are the same operator surface:
//!
//! * `/ui/settings` — persistent/transient `_cluster/settings` with the server's
//!   validation, an `_cluster/allocation/explain` probe, and a health history
//!   that is **sampled by this page** from real `_cluster/health` responses
//!   (the cluster keeps no history endpoint, and the page says so).
//! * `/ui/snapshots` — filesystem repository registration, snapshot create,
//!   delete and restore through `_snapshot`, with SLM reported as refused
//!   (`OS-D13-003`).
//!
//! Reroute lives on the shard explorer (`T213`) and is not duplicated here.

use crate::ui_components::{
    checkbox_field, dialog, drawer, json_editor, panel, skeleton, text_field,
};
use maud::{Markup, html};

/// `/ui/settings`.
pub fn os_settings_panel() -> Markup {
    html! {
        div class="ss-stack" id="os-settings" {
            section class="ss-panel" id="os-settings-panel" aria-labelledby="os-settings-title" {
                div class="ss-panel-head" {
                    h2 id="os-settings-title" { "Cluster settings" }
                    p class="ss-fresh" id="os-settings-fresh" role="status" aria-live="polite" { "not loaded yet" }
                }
                p class="hint" {
                    "Read with "
                    code { "GET /_cluster/settings?include_defaults=false" }
                    " and written with "
                    code { "PUT /_cluster/settings" }
                    ". This build validates dynamic keys and names the ones it supports: "
                    code { "search.max_buckets" }
                    ", "
                    code { "index.max_result_window" }
                    ", "
                    code { "cluster.blocks.read_only" }
                    " and "
                    code { "cluster.max_shards_per_node" }
                    ". Any other key is refused by name, never silently stored."
                }
                div class="row" {
                    button type="button" class="secondary" id="os-settings-refresh" { "Load" }
                    button type="button" id="os-settings-save" { "Save" }
                }
                div class="ss-error" id="os-settings-error" role="alert" hidden {}
                div class="ss-stack--split" {
                    (json_editor("os-settings-persistent", "persistent", "{\n  \"persistent\": {}\n}"))
                    (json_editor("os-settings-transient", "transient", "{\n  \"transient\": {}\n}"))
                }
                div id="os-settings-body" data-ss-scroll="1" { (skeleton("os-settings-body-skeleton", 3)) }
            }
            (panel("os-allocation", "Allocation explain", html! {
                p class="hint" {
                    "Sends "
                    code { "GET /_cluster/allocation/explain" }
                    " with the index and shard below. The explanation is the real placement planner's "
                    "decision and the durable shard manifest: a started primary and a replica that "
                    "cannot satisfy anti-affinity each report their own decider."
                }
                div class="row" {
                    (text_field("os-allocation-index", "Index", "", None))
                    (text_field("os-allocation-shard", "Shard", "0", None))
                    (text_field("os-allocation-primary", "Primary", "true", Some("true or false")))
                    button type="button" class="secondary" id="os-allocation-run" { "Explain" }
                }
                div class="ss-error" id="os-allocation-error" role="alert" hidden {}
                div id="os-allocation-body" {}
            }))
            (panel("os-health-history", "Health history (sampled by this page)", html! {
                p class="hint" {
                    "Each point is one real "
                    code { "_cluster/health" }
                    " response taken while this page is open. The cluster keeps no history endpoint, "
                    "so a reload starts a new series."
                }
                div id="os-health-history-chart" {}
                div class="row" {
                    button type="button" class="secondary" id="os-health-sample" { "Sample now" }
                    button type="button" class="secondary" id="os-health-clear" { "Clear samples" }
                }
                div class="ss-error" id="os-health-error" role="alert" hidden {}
            }))
        }
    }
}

/// `/ui/snapshots`.
pub fn os_snapshots_panel() -> Markup {
    html! {
        div class="ss-stack" id="os-snapshots" {
            section class="ss-panel" id="os-snapshots-panel" aria-labelledby="os-snapshots-title" {
                div class="ss-panel-head" {
                    h2 id="os-snapshots-title" { "Snapshots" }
                    p class="ss-fresh" id="os-snapshots-fresh" role="status" aria-live="polite" { "not loaded yet" }
                }
                p class="hint" {
                    "This build serves "
                    code { "GET|PUT|DELETE /_snapshot/{repository}" }
                    " but no repository list, so a repository is addressed by name. SLM ("
                    code { "_slm" }
                    ") is refused by name and is not offered."
                }
                div class="row" {
                    (text_field("os-snap-repo", "Repository", "", Some("the registered repository name")))
                    button type="button" class="secondary" id="os-snap-repo-load" { "Load repository" }
                    button type="button" class="secondary" id="os-snap-repo-register-open" { "Register repository" }
                    button type="button" class="secondary" id="os-snap-repo-delete" { "Delete repository" }
                }
                div class="ss-error" id="os-snap-repo-error" role="alert" hidden {}
                div id="os-snap-repo-body" { (skeleton("os-snap-repo-skeleton", 2)) }
            }
            section class="ss-panel" id="os-snapshots-list-panel" aria-labelledby="os-snapshots-list-title" {
                div class="ss-panel-head" {
                    h2 id="os-snapshots-list-title" { "Snapshots in this repository" }
                    p class="ss-fresh" id="os-snapshots-list-fresh" role="status" aria-live="polite" { "not loaded yet" }
                }
                div class="row" {
                    button type="button" class="secondary" id="os-snap-refresh" { "Refresh list" }
                    button type="button" id="os-snap-create-open" { "Create snapshot" }
                    button type="button" class="secondary" id="os-snap-restore-open" { "Restore snapshot" }
                    button type="button" class="secondary" id="os-snap-delete-open" { "Delete snapshot" }
                }
                div class="ss-error" id="os-snapshots-error" role="alert" hidden {}
                div id="os-snapshots-body" data-ss-scroll="1" { (skeleton("os-snapshots-skeleton", 4)) }
            }
            (snapshot_drawers())
        }
    }
}

fn snapshot_drawers() -> Markup {
    html! {
        (drawer(
            "os-snap-repo-drawer",
            "Register repository",
            html! {
                p class="hint" {
                    "Sent to "
                    code { "PUT /_snapshot/{repository}" }
                    ". Only the filesystem type is served; the body is the server's to validate."
                }
                (text_field("os-snap-repo-new", "Repository name", "", None))
                (json_editor(
                    "os-snap-repo-body",
                    "Repository definition",
                    "{\n  \"type\": \"fs\",\n  \"settings\": { \"location\": \"/var/lib/spacestorage/snapshots\" }\n}"
                ))
                div class="row" {
                    button type="button" id="os-snap-repo-submit" { "Register" }
                    button type="button" class="secondary" data-ss-close="os-snap-repo-drawer" { "Cancel" }
                }
                div class="ss-error" id="os-snap-repo-drawer-error" role="alert" hidden {}
            },
        ))
        (drawer(
            "os-snap-create-drawer",
            "Create snapshot",
            html! {
                p class="hint" {
                    code { "PUT /_snapshot/{repository}/{snapshot}" }
                    " with the indices below. "
                    code { "include_global_state: true" }
                    " is refused by name because this build captures index data only."
                }
                (text_field("os-snap-new-name", "Snapshot name", "", None))
                (text_field("os-snap-new-indices", "Indices (comma separated)", "", Some("empty means every index")))
                (checkbox_field("os-snap-new-wait", "wait_for_completion", true))
                div class="row" {
                    button type="button" id="os-snap-create-submit" { "Create snapshot" }
                    button type="button" class="secondary" data-ss-close="os-snap-create-drawer" { "Cancel" }
                }
                div class="ss-error" id="os-snap-create-error" role="alert" hidden {}
            },
        ))
        (drawer(
            "os-snap-restore-drawer",
            "Restore snapshot",
            html! {
                p class="hint" { "Sent to " code { "POST /_snapshot/{repository}/{snapshot}/_restore" } "." }
                (text_field("os-snap-restore-name", "Snapshot name", "", None))
                (text_field("os-snap-restore-indices", "Indices (comma separated)", "", Some("empty restores the whole snapshot")))
                (text_field("os-snap-rename-pattern", "rename_pattern", "", None))
                (text_field("os-snap-rename-replacement", "rename_replacement", "", None))
                (checkbox_field("os-snap-restore-wait", "wait_for_completion", true))
                div class="row" {
                    button type="button" id="os-snap-restore-submit" { "Restore" }
                    button type="button" class="secondary" data-ss-close="os-snap-restore-drawer" { "Cancel" }
                }
                div class="ss-error" id="os-snap-restore-error" role="alert" hidden {}
            },
        ))
        (dialog(
            "os-snap-delete-dialog",
            "Delete this snapshot?",
            html! {
                p { "The snapshot is removed from the repository. Restoring it afterwards is impossible." }
                (text_field("os-snap-delete-name", "Snapshot name", "", None))
                div class="row" {
                    button type="button" class="danger" id="os-snap-delete-confirm" { "Delete snapshot" }
                    button type="button" class="secondary" data-ss-close="os-snap-delete-dialog" { "Cancel" }
                }
                div class="ss-error" id="os-snap-delete-error" role="alert" hidden {}
            },
        ))
    }
}
