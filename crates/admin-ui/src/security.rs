//! Security pages — `023` T219 (`FR-OS-1613`, `OS-D13-002`).
//!
//! Read-only views of the native stores the handler serves:
//! `GET /_plugins/_security/api/{account,roles,rolesmapping,internalusers,audit}`
//! plus `GET /_security/_authenticate` and `GET /_plugins/_security/authinfo`.
//!
//! There is no API-key endpoint and no user/role mutation endpoint in this
//! build, so the page ships **no control** for them: a dead button would be a
//! lie (`FR-OS-1616`). The surfaces that are absent are listed with the reason
//! they are absent, and a node without a wired identity store answers with the
//! handler's own refusal, which every panel prints verbatim.

use crate::ui_components::{panel, skeleton};
use maud::{html, Markup};

/// `/ui/security`.
pub fn os_security_panel() -> Markup {
    html! {
        div class="ss-stack" id="os-security" {
            section class="ss-panel" id="os-security-panel" aria-labelledby="os-security-title" {
                div class="ss-panel-head" {
                    h2 id="os-security-title" { "Security" }
                    p class="ss-fresh" id="os-security-fresh" role="status" aria-live="polite" { "not loaded yet" }
                }
                p class="hint" {
                    "Read-only. Roles, role mappings, internal users and the audit log come from the native "
                    "stores; the account panel shows the caller the endpoint resolved."
                }
                div class="row" {
                    button type="button" class="secondary" id="os-security-refresh" { "Refresh" }
                }
                div class="ss-error" id="os-security-error" role="alert" hidden {}
            }
            (panel("os-security-account", "Account", html! {
                p class="hint" { "From " code { "_plugins/_security/api/account" } ", " code { "_security/_authenticate" } " and " code { "_plugins/_security/authinfo" } "." }
                div id="os-security-account-body" { (skeleton("os-security-account-skeleton", 3)) }
            }))
            (panel("os-security-roles", "Roles", html! {
                p class="hint" { "From " code { "GET /_plugins/_security/api/roles" } "." }
                div id="os-security-roles-body" data-ss-scroll="1" { (skeleton("os-security-roles-skeleton", 3)) }
            }))
            (panel("os-security-mappings", "Role mappings", html! {
                p class="hint" { "From " code { "GET /_plugins/_security/api/rolesmapping" } ", inverted to role → users by the server." }
                div id="os-security-mappings-body" data-ss-scroll="1" { (skeleton("os-security-mappings-skeleton", 3)) }
            }))
            (panel("os-security-users", "Internal users", html! {
                p class="hint" { "From " code { "GET /_plugins/_security/api/internalusers" } ", rendered as the server returns it." }
                div id="os-security-users-body" data-ss-scroll="1" { (skeleton("os-security-users-skeleton", 3)) }
            }))
            (panel("os-security-audit", "Audit log", html! {
                p class="hint" { "From " code { "GET /_plugins/_security/api/audit" } "." }
                div id="os-security-audit-body" data-ss-scroll="1" { (skeleton("os-security-audit-skeleton", 3)) }
            }))
            (panel("os-security-absent", "Not available in this build", html! {
                table class="ss-table ss-table--compact" {
                    caption { "Security surfaces this build does not serve" }
                    thead { tr { th scope="col" { "Surface" } th scope="col" { "Why it is absent" } } }
                    tbody {
                        tr {
                            td { "API keys" }
                            td { "No API-key management endpoint exists; credentials resolve, but there is nothing to list or mint." }
                        }
                        tr {
                            td { "User, role and security-config mutation" }
                            td { "The handler refuses mutation by name; the page is read-only." }
                        }
                        tr {
                            td { "Document-level and field-level security" }
                            td { "Not implemented; authorization is index-pattern scoped." }
                        }
                    }
                }
            }))
        }
    }
}
