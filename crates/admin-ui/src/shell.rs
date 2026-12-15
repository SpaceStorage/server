//! Shell section dispatch, pagination (R5), and affordance filtering.
//! Contracts: `specs/018-admin-ui-modernization/contracts/shell-http.md`.

use serde::{Deserialize, Serialize};

pub const DEFAULT_LIMIT: u32 = 50;
pub const MAX_LIMIT: u32 = 100;
pub const PAGE_BYTE_CAP: usize = 256 * 1024;
pub const DESCRIPTOR_SCAN_CAP: usize = 10_000;

/// Section identifiers per shell-http contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellSection {
    Overview,
    Namespaces,
    Nodes,
    Monitoring,
    Jobs,
    Audit,
    Map,
    Browse,
    // Native CQL engine console (`cassandra-ui.js`). Cluster-scoped only.
    Cassandra,
    // ClickHouse analytics console (`ch-ui.js`, `FR-CH-222`–`FR-CH-227`).
    // Cluster-scoped only and mounted only when a ClickHouse engine is open.
    ClickHouse,
    // `023` search console (`FR-OS-1614`). Every section is deep-linkable.
    Indices,
    Shards,
    DataStreams,
    Ingest,
    SearchWorkbench,
    Discover,
    Visualize,
    Dashboards,
    Snapshots,
    Security,
    Settings,
}

impl ShellSection {
    pub fn from_path(path: &str) -> Option<Self> {
        let path = path.trim_end_matches('/');
        // The ClickHouse console only exists in a build that links it.
        let clickhouse = cfg!(feature = "ch-ui");
        match path {
            "/ui/overview" => Some(Self::Overview),
            p if p == "/ui/namespaces" || p.starts_with("/ui/namespaces/") => {
                Some(Self::Namespaces)
            }
            p if p == "/ui/nodes" || p.starts_with("/ui/nodes/") => Some(Self::Nodes),
            p if p == "/ui/monitoring" || p.starts_with("/ui/monitoring/") => {
                Some(Self::Monitoring)
            }
            p if p == "/ui/jobs" || p.starts_with("/ui/jobs/") => Some(Self::Jobs),
            "/ui/audit" => Some(Self::Audit),
            "/ui/map" => Some(Self::Map),
            "/ui/browse" => Some(Self::Browse),
            p if p == "/ui/cassandra" || p.starts_with("/ui/cassandra/") => Some(Self::Cassandra),
            p if clickhouse && (p == "/ui/ch" || p.starts_with("/ui/ch/")) => {
                Some(Self::ClickHouse)
            }
            p if p == "/ui/indices" || p.starts_with("/ui/indices/") => Some(Self::Indices),
            "/ui/shards" => Some(Self::Shards),
            "/ui/data-streams" => Some(Self::DataStreams),
            "/ui/ingest" => Some(Self::Ingest),
            "/ui/search" => Some(Self::SearchWorkbench),
            "/ui/discover" => Some(Self::Discover),
            "/ui/visualize" => Some(Self::Visualize),
            "/ui/dashboards" => Some(Self::Dashboards),
            "/ui/snapshots" => Some(Self::Snapshots),
            "/ui/security" => Some(Self::Security),
            "/ui/settings" => Some(Self::Settings),
            _ => None,
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Overview => "overview",
            Self::Namespaces => "namespaces",
            Self::Nodes => "nodes",
            Self::Monitoring => "monitoring",
            Self::Jobs => "jobs",
            Self::Audit => "audit",
            Self::Map => "map",
            Self::Browse => "browse",
            Self::Cassandra => "cassandra",
            Self::ClickHouse => "clickhouse",
            Self::Indices => "indices",
            Self::Shards => "shards",
            Self::DataStreams => "data-streams",
            Self::Ingest => "ingest",
            Self::SearchWorkbench => "search",
            Self::Discover => "discover",
            Self::Visualize => "visualize",
            Self::Dashboards => "dashboards",
            Self::Snapshots => "snapshots",
            Self::Security => "security",
            Self::Settings => "settings",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Namespaces => "Namespaces",
            Self::Nodes => "Nodes",
            Self::Monitoring => "Monitoring",
            Self::Jobs => "Jobs",
            Self::Audit => "Audit",
            Self::Map => "Cluster map",
            Self::Browse => "Browse",
            Self::Cassandra => "Cassandra",
            Self::ClickHouse => "ClickHouse",
            Self::Indices => "Indices",
            Self::Shards => "Shards",
            Self::DataStreams => "Data streams",
            Self::Ingest => "Ingest",
            Self::SearchWorkbench => "Search",
            Self::Discover => "Discover",
            Self::Visualize => "Visualize",
            Self::Dashboards => "Dashboards",
            Self::Snapshots => "Snapshots",
            Self::Security => "Security",
            Self::Settings => "Settings",
        }
    }

    /// Stable deep link (`FR-OS-1614`). A detail page appends its own id.
    pub fn href(self) -> &'static str {
        match self {
            Self::Overview => "/ui/overview",
            Self::Namespaces => "/ui/namespaces",
            Self::Nodes => "/ui/nodes",
            Self::Monitoring => "/ui/monitoring",
            Self::Jobs => "/ui/jobs",
            Self::Audit => "/ui/audit",
            Self::Map => "/ui/map",
            Self::Browse => "/ui/browse",
            Self::Cassandra => "/ui/cassandra",
            Self::ClickHouse => "/ui/ch",
            Self::Indices => "/ui/indices",
            Self::Shards => "/ui/shards",
            Self::DataStreams => "/ui/data-streams",
            Self::Ingest => "/ui/ingest",
            Self::SearchWorkbench => "/ui/search",
            Self::Discover => "/ui/discover",
            Self::Visualize => "/ui/visualize",
            Self::Dashboards => "/ui/dashboards",
            Self::Snapshots => "/ui/snapshots",
            Self::Security => "/ui/security",
            Self::Settings => "/ui/settings",
        }
    }

    /// `023` search-console sections (everything after `Browse`).
    pub fn is_search_console(self) -> bool {
        !matches!(
            self,
            Self::Overview
                | Self::Namespaces
                | Self::Nodes
                | Self::Monitoring
                | Self::Jobs
                | Self::Audit
                | Self::Map
                | Self::Browse
                | Self::Cassandra
                | Self::ClickHouse
        )
    }

    pub fn affordance_key(self) -> Option<&'static str> {
        match self {
            Self::Overview | Self::Namespaces | Self::Nodes | Self::Jobs => None,
            Self::Monitoring => Some("metrics_read"),
            Self::Audit => Some("audit_read"),
            Self::Map => Some("map"),
            Self::Browse => Some("browse"),
            // The search console follows the caller's session scope; the page
            // itself is what reports a refusal (`FR-OS-1623`).
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UiAffordances {
    pub namespace_write: bool,
    pub quota_replace: bool,
    pub config_reload: bool,
    pub cluster_stop: bool,
    pub node_drain: bool,
    pub job_control: bool,
    pub audit_read: bool,
    pub metrics_read: bool,
    pub map: bool,
    pub browse: bool,
}

/// Sections visible in nav for the given affordances (US1 T026).
pub fn nav_sections(aff: &UiAffordances) -> Vec<ShellSection> {
    use ShellSection::*;
    let all = [
        Overview,
        Namespaces,
        Nodes,
        Monitoring,
        Jobs,
        Audit,
        Map,
        Browse,
        Cassandra,
        ClickHouse,
        Indices,
        Shards,
        DataStreams,
        Ingest,
        SearchWorkbench,
        Discover,
        Visualize,
        Dashboards,
        Snapshots,
        Security,
        Settings,
    ];
    all.into_iter()
        .filter(|s| match s.affordance_key() {
            None => true,
            Some("metrics_read") => aff.metrics_read,
            Some("audit_read") => aff.audit_read,
            Some("map") => aff.map,
            Some("browse") => aff.browse,
            Some(_) => true,
        })
        .collect()
}

/// Namespace in `/ui/monitoring/namespaces/{name}` when present.
pub fn monitoring_namespace_from_path(path: &str) -> Option<String> {
    let path = path.trim_end_matches('/');
    let rest = path.strip_prefix("/ui/monitoring/namespaces/")?;
    if rest.is_empty() || rest.contains('/') {
        return None;
    }
    Some(rest.to_string())
}

/// Namespace in `/ui/namespaces/{name}` when present.
pub fn namespace_from_path(path: &str) -> Option<String> {
    let path = path.trim_end_matches('/');
    let rest = path.strip_prefix("/ui/namespaces/")?;
    if rest.is_empty() || rest.contains('/') {
        return None;
    }
    Some(rest.to_string())
}

/// Direct link refusal for namespace-scoped principals (US1 T031).
pub fn check_namespace_path(
    path: &str,
    scope: &str,
    allowed: &[String],
) -> Result<(), &'static str> {
    if scope == "cluster" {
        return Ok(());
    }
    let Some(ns) = namespace_from_path(path).or_else(|| monitoring_namespace_from_path(path))
    else {
        return Ok(());
    };
    if allowed.iter().any(|n| n == &ns) {
        Ok(())
    } else {
        Err("You do not have access to this namespace.")
    }
}

/// Verb-gated nav flags for namespace scope (`027`).
#[derive(Debug, Clone, Copy, Default)]
pub struct NavAffordances {
    pub metrics_read: bool,
    pub audit_read: bool,
    pub browse: bool,
}

/// Whether a section is meaningful for namespace scope (nav may hide cluster-only affordances).
pub fn section_allowed_for_scope(section: ShellSection, scope: &str) -> bool {
    section_allowed_for_scope_with_aff(section, scope, None)
}

/// Namespace nav gates sections that need a verb (`027` shell-isolation.md).
pub fn section_allowed_for_scope_with_aff(
    section: ShellSection,
    scope: &str,
    aff: Option<&NavAffordances>,
) -> bool {
    let aff = aff.copied().unwrap_or_default();
    if scope == "cluster" {
        return true;
    }
    match section {
        ShellSection::Overview | ShellSection::Namespaces => true,
        ShellSection::Monitoring => aff.metrics_read,
        ShellSection::Audit => aff.audit_read,
        ShellSection::Browse => aff.browse,
        ShellSection::Nodes
        | ShellSection::Jobs
        | ShellSection::Map
        | ShellSection::Cassandra
        | ShellSection::ClickHouse
        | ShellSection::Indices
        | ShellSection::Shards
        | ShellSection::DataStreams
        | ShellSection::Ingest
        | ShellSection::SearchWorkbench
        | ShellSection::Discover
        | ShellSection::Visualize
        | ShellSection::Dashboards
        | ShellSection::Snapshots
        | ShellSection::Security
        | ShellSection::Settings => false,
    }
}

/// One capability-matrix row a page depends on, as the page renders it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapabilityRef {
    pub feature_id: &'static str,
    pub capability: &'static str,
    /// `implemented` | `partial` | `unsupported` | `not_applicable`, copied
    /// from `spacestorage_search::capability::ROWS`. A test in
    /// `crates/admin-ui/tests/ui_search_pages.rs` fails when the two disagree,
    /// so a page cannot claim a capability the matrix does not back
    /// (`FR-OS-1613`, `FR-OS-1615`).
    pub status: &'static str,
}

impl CapabilityRef {
    pub fn is_implemented(&self) -> bool {
        self.status == "implemented"
    }

    /// `partial` means the row has a real endpoint for a documented subset. A
    /// page may ship on it only when it states the documented limitation, which
    /// [`PageCapability::is_backed`] enforces.
    pub fn is_partial(&self) -> bool {
        self.status == "partial"
    }

    /// Whether this row can back a shipped page at all.
    pub fn is_supported(&self) -> bool {
        self.is_implemented() || self.is_partial()
    }
}

/// What one search-console page depends on, and whether this build ships it.
#[derive(Debug, Clone, Copy)]
pub struct PageCapability {
    pub section: ShellSection,
    /// Rows that must all be `implemented` or `partial` for the page to be
    /// backed.
    pub required: &'static [CapabilityRef],
    /// Rows the page documents but does not require (`partial` /
    /// `not_applicable` surfaces it reports honestly).
    pub notes: &'static [CapabilityRef],
    /// The documented limitation a `partial` required row carries. A page that
    /// ships on a `partial` row must list at least one limitation and mention
    /// that row id, so a partial capability can never be presented as complete.
    pub limitations: &'static [&'static str],
    /// Task that delivers the page. `None` means this build ships it.
    pub owner_task: Option<&'static str>,
}

impl PageCapability {
    /// The capability matrix backs every required row, and every `partial`
    /// required row is paired with a documented limitation.
    pub fn is_backed(&self) -> bool {
        if self.owner_task.is_some() || !self.required.iter().all(CapabilityRef::is_supported) {
            return false;
        }
        self.required
            .iter()
            .filter(|row| row.is_partial())
            .all(|row| {
                self.limitations
                    .iter()
                    .any(|text| text.contains(row.feature_id))
            })
    }

    /// Rows to print in the "not available in this build" panel.
    pub fn blocked_rows(&self) -> Vec<CapabilityRef> {
        self.required
            .iter()
            .chain(self.notes.iter())
            .copied()
            .filter(|row| !row.is_supported())
            .collect()
    }

    /// Honest reason for an unavailable page.
    pub fn reason(&self) -> String {
        if let Some(task) = self.owner_task {
            return format!("the page is not implemented in this build ({task})");
        }
        let blocked = self.blocked_rows();
        if blocked.is_empty() {
            return "the capability matrix does not back this page".to_string();
        }
        let rows = blocked
            .iter()
            .map(|row| format!("{}({})", row.feature_id, row.status))
            .collect::<Vec<_>>()
            .join(", ");
        format!("the capability matrix marks this page {}", rows)
    }
}

const R_HEALTH: CapabilityRef = CapabilityRef {
    feature_id: "OS-D13-001",
    capability: "`_cluster/health` computed from real shard state",
    status: "implemented",
};
const R_CLUSTER_STATS: CapabilityRef = CapabilityRef {
    feature_id: "OS-D13-007",
    capability: "`_cluster/stats` real counters",
    status: "implemented",
};
const R_CLUSTER_STATE: CapabilityRef = CapabilityRef {
    feature_id: "OS-D13-004",
    capability: "Routed cluster state (`_cluster/state`) and dynamic `_cluster/settings`",
    status: "implemented",
};
const R_NODES: CapabilityRef = CapabilityRef {
    feature_id: "OS-D13-008",
    capability: "`_nodes`, `_nodes/{id}`, `_nodes/stats`, `_nodes/{id}/stats`",
    status: "implemented",
};
const R_CAT: CapabilityRef = CapabilityRef {
    feature_id: "OS-D13-009",
    capability: "`_cat` tables with `?format=json|yaml|text`, `?h=`, `?v`, `?help`",
    status: "implemented",
};
const R_HOT_THREADS: CapabilityRef = CapabilityRef {
    feature_id: "OS-D13-012",
    capability: "`_nodes/hot_threads` JVM thread dump",
    status: "not_applicable",
};
const R_CREATE: CapabilityRef = CapabilityRef {
    feature_id: "OS-D2-001",
    capability: "Create index (`PUT /{index}`)",
    status: "implemented",
};
const R_GET: CapabilityRef = CapabilityRef {
    feature_id: "OS-D2-003",
    capability: "Get index (`GET /{index}`)",
    status: "implemented",
};
const R_DELETE: CapabilityRef = CapabilityRef {
    feature_id: "OS-D2-004",
    capability: "Delete index (`DELETE /{index}`)",
    status: "implemented",
};
const R_OPEN_CLOSE: CapabilityRef = CapabilityRef {
    feature_id: "OS-D2-011",
    capability: "Open/close index (`POST /{index}/_open`, `/_close`)",
    status: "implemented",
};
const R_STATS_SEGMENTS: CapabilityRef = CapabilityRef {
    feature_id: "OS-D2-013",
    capability: "Per-index stats and segments (`GET /{index}/_stats`, `/_segments`)",
    status: "implemented",
};
const R_MULTI_SHARD: CapabilityRef = CapabilityRef {
    feature_id: "OS-D2-005",
    capability: "Multi-shard index creation (`number_of_shards > 1`)",
    status: "partial",
};
const R_DATA_STREAMS: CapabilityRef = CapabilityRef {
    feature_id: "OS-D10-001",
    capability: "Data streams and index lifecycle management",
    status: "partial",
};
const R_INGEST: CapabilityRef = CapabilityRef {
    feature_id: "OS-D11-001",
    capability: "Ingest pipelines and processors",
    status: "implemented",
};
const R_SQL_PPL: CapabilityRef = CapabilityRef {
    feature_id: "OS-D12-001",
    capability: "SQL and PPL query endpoints",
    status: "implemented",
};
const R_DSL: CapabilityRef = CapabilityRef {
    feature_id: "OS-D6-001",
    capability: "`match_all` with `from`/`size`",
    status: "implemented",
};
const R_AGGS: CapabilityRef = CapabilityRef {
    feature_id: "OS-D7-001",
    capability: "Aggregations (`terms`, `histogram`, `date_histogram`, `range`, `filter`, …)",
    status: "partial",
};
const R_SNAPSHOTS: CapabilityRef = CapabilityRef {
    feature_id: "OS-D13-003",
    capability: "Snapshots and SLM (`_snapshot`, `_slm`)",
    status: "partial",
};
const R_SECURITY: CapabilityRef = CapabilityRef {
    feature_id: "OS-D13-002",
    capability: "Authorization model (`_security`, roles, index patterns, audit)",
    status: "partial",
};
const R_SETTINGS: CapabilityRef = CapabilityRef {
    feature_id: "OS-D13-004",
    capability: "Routed cluster state (`_cluster/state`) and dynamic `_cluster/settings`",
    status: "implemented",
};
const R_TEMPLATES: CapabilityRef = CapabilityRef {
    feature_id: "OS-D2-006",
    capability: "Composable index templates (`/_index_template`)",
    status: "implemented",
};
const R_ALIASES: CapabilityRef = CapabilityRef {
    feature_id: "OS-D2-008",
    capability: "Alias management APIs (`_alias`, `_aliases`, `/{index}/_alias`)",
    status: "implemented",
};
const R_FIELD_CAPS: CapabilityRef = CapabilityRef {
    feature_id: "OS-D4-003",
    capability: "Field capabilities (`GET /_field_caps`)",
    status: "implemented",
};
const R_PROFILE: CapabilityRef = CapabilityRef {
    feature_id: "OS-D6-047",
    capability: "`profile` and the search profiler",
    status: "unsupported",
};

/// Every search-console page with the matrix rows it depends on
/// (`FR-OS-1613`/`FR-OS-1614`).
pub const SEARCH_PAGES: &[PageCapability] = &[
    PageCapability {
        section: ShellSection::Overview,
        required: &[R_HEALTH, R_CLUSTER_STATS, R_CLUSTER_STATE],
        notes: &[],
        limitations: &[],
        owner_task: None,
    },
    PageCapability {
        section: ShellSection::Nodes,
        required: &[R_NODES, R_CAT],
        notes: &[R_HOT_THREADS],
        limitations: &[],
        owner_task: None,
    },
    PageCapability {
        section: ShellSection::Indices,
        required: &[R_CREATE, R_GET, R_DELETE, R_OPEN_CLOSE, R_STATS_SEGMENTS],
        notes: &[R_MULTI_SHARD],
        limitations: &[],
        owner_task: None,
    },
    PageCapability {
        section: ShellSection::Shards,
        required: &[R_HEALTH, R_CLUSTER_STATE, R_CAT],
        notes: &[],
        limitations: &[],
        owner_task: None,
    },
    PageCapability {
        section: ShellSection::DataStreams,
        required: &[R_TEMPLATES, R_ALIASES, R_DATA_STREAMS],
        notes: &[],
        limitations: &[
            "OS-D10-001: one search or write request targets one concrete index; a generation chain with more than one backing index is refused with `data_stream_search` instead of being merged, so this page shows every generation and acts on the current write index",
            "OS-D10-001: the `shrink`, `allocate`/`allocation`, `set_priority`, `freeze`, `searchable_snapshot` and `downsample` actions are refused by name when a policy is written",
        ],
        owner_task: None,
    },
    PageCapability {
        section: ShellSection::Ingest,
        required: &[R_INGEST],
        notes: &[],
        limitations: &[],
        owner_task: None,
    },
    PageCapability {
        section: ShellSection::SearchWorkbench,
        required: &[R_DSL, R_SQL_PPL],
        notes: &[R_PROFILE],
        limitations: &[],
        owner_task: None,
    },
    PageCapability {
        section: ShellSection::Discover,
        required: &[R_DSL, R_FIELD_CAPS],
        notes: &[],
        limitations: &[],
        owner_task: None,
    },
    PageCapability {
        section: ShellSection::Visualize,
        required: &[R_AGGS],
        notes: &[],
        limitations: &[
            "OS-D7-001: only the terms, histogram, date_histogram, range, filter and metric aggregations the engine executes are offered; nested, geo and the other named families are refused by name",
            "OS-D7-001: a visualization targets one concrete index, one alias, or the current write index of a generation chain",
        ],
        owner_task: None,
    },
    PageCapability {
        section: ShellSection::Dashboards,
        required: &[R_DSL, R_AGGS],
        notes: &[],
        limitations: &[
            "OS-D7-001: a panel can only use the aggregation families the engine executes; a refused aggregation is printed with the server's own reason",
            "OS-D7-001: a dashboard document is stored through the document API in an index the operator names; this build has no saved-objects service",
        ],
        owner_task: None,
    },
    PageCapability {
        section: ShellSection::Snapshots,
        required: &[R_SNAPSHOTS],
        notes: &[],
        limitations: &[
            "OS-D13-003: SLM policies (`_slm`) are refused by name; a snapshot is taken and restored explicitly",
            "OS-D13-003: only the filesystem repository is served; the S3 repository needs the `019` object-store library API",
        ],
        owner_task: None,
    },
    PageCapability {
        section: ShellSection::Security,
        required: &[R_SECURITY],
        notes: &[],
        limitations: &[
            "OS-D13-002: the page is read-only; user, role and security-config mutation is refused by name",
            "OS-D13-002: no API-key management endpoint exists in this build, so the page offers none instead of a dead control",
            "OS-D13-002: document-level and field-level security do not exist, and a node without a wired identity store answers with the handler's own refusal",
        ],
        owner_task: None,
    },
    PageCapability {
        section: ShellSection::Settings,
        required: &[R_SETTINGS, R_CLUSTER_STATS],
        notes: &[],
        limitations: &[
            "`_cluster/allocation/explain` names the real `010` planner decision; with one data node a replica copy is `same_shard`-refused rather than allocated",
        ],
        owner_task: None,
    },
];

/// The capability record for a search-console section.
pub fn page_capability(section: ShellSection) -> Option<&'static PageCapability> {
    SEARCH_PAGES.iter().find(|page| page.section == section)
}

/// One breadcrumb: label plus the link it points at (`None` = current page).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Crumb {
    pub label: String,
    pub href: Option<String>,
}

/// Breadcrumbs for a path (`FR-OS-1614`). Detail pages keep their filter/time
/// state in the query string, which the caller passes through.
pub fn breadcrumbs(section: ShellSection, path: &str) -> Vec<Crumb> {
    let mut crumbs = vec![
        Crumb {
            label: "Console".to_string(),
            href: Some("/ui/overview".to_string()),
        },
        Crumb {
            label: section.label().to_string(),
            href: if path.trim_end_matches('/') == section.href() {
                None
            } else {
                Some(section.href().to_string())
            },
        },
    ];
    if let Some(detail) = detail_id(section, path) {
        crumbs.push(Crumb {
            label: detail,
            href: None,
        });
    }
    crumbs
}

/// The detail id in `/ui/indices/{name}` (or `nodes/{id}`, `jobs/{id}`).
pub fn detail_id(section: ShellSection, path: &str) -> Option<String> {
    let base = section.href().trim_end_matches('/');
    let rest = path
        .trim_end_matches('/')
        .strip_prefix(base)?
        .trim_start_matches('/');
    if rest.is_empty() || rest.contains('/') {
        return None;
    }
    Some(rest.to_string())
}

impl UiAffordances {
    pub fn cluster_admin() -> Self {
        Self {
            namespace_write: true,
            quota_replace: true,
            config_reload: true,
            cluster_stop: true,
            node_drain: true,
            job_control: true,
            audit_read: true,
            metrics_read: true,
            map: true,
            browse: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PageParams {
    pub limit: u32,
    pub cursor: Option<String>,
}

impl Default for PageParams {
    fn default() -> Self {
        Self {
            limit: DEFAULT_LIMIT,
            cursor: None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum LimitError {
    Exceeded,
}

/// Parse `limit` query: default 50, reject outside 1–100.
pub fn parse_limit(raw: Option<&str>) -> Result<u32, LimitError> {
    let limit = match raw {
        None | Some("") => DEFAULT_LIMIT,
        Some(s) => s.parse::<u32>().map_err(|_| LimitError::Exceeded)?,
    };
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(LimitError::Exceeded);
    }
    Ok(limit)
}

/// Build opaque cursor from last row key (stable sort key).
pub fn encode_cursor(key: &str) -> String {
    key.to_string()
}

pub fn decode_cursor(cursor: &str) -> Option<String> {
    if cursor.is_empty() {
        None
    } else {
        Some(cursor.to_string())
    }
}

/// Close a JSON page when the next row would exceed `PAGE_BYTE_CAP`; set `next_cursor`.
pub fn page_close_on_byte_budget<T: Serialize>(
    rows: &mut Vec<T>,
    sort_keys: &mut Vec<String>,
    serializer: impl Fn(&T) -> serde_json::Value,
) -> Option<String> {
    let mut size = 2; // `[]`
    let mut keep = 0;
    for row in rows.iter() {
        let json = serde_json::to_vec(&serializer(row)).unwrap_or_default();
        let next = size + json.len() + if keep > 0 { 1 } else { 0 };
        if next > PAGE_BYTE_CAP {
            break;
        }
        size = next;
        keep += 1;
    }
    if keep < rows.len() {
        let next_key = sort_keys.get(keep).cloned();
        rows.truncate(keep);
        sort_keys.truncate(keep);
        return next_key.map(|k| encode_cursor(&k));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limit_default_and_cap() {
        assert_eq!(parse_limit(None).unwrap(), 50);
        assert_eq!(parse_limit(Some("100")).unwrap(), 100);
        assert!(parse_limit(Some("101")).is_err());
        assert!(parse_limit(Some("0")).is_err());
    }

    #[test]
    fn cursor_roundtrip() {
        let c = encode_cursor("acme");
        assert_eq!(decode_cursor(&c).as_deref(), Some("acme"));
    }
}
