use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(name = "spacestorage", about = "SpaceStorage admin CLI")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    Validate {
        config: PathBuf,
        #[arg(long = "set")]
        set: Vec<String>,
    },
    Status {
        #[arg(long)]
        endpoint: Option<String>,
    },
    /// List recent query executions (005).
    Executions {
        #[arg(long)]
        endpoint: Option<String>,
    },
    /// Explain a SQL statement without executing (005).
    Explain {
        sql: String,
        #[arg(long)]
        endpoint: Option<String>,
    },
    /// List / wait / cancel async query jobs (005 slice 8).
    Jobs {
        #[command(subcommand)]
        action: Option<JobsAction>,
        #[arg(long)]
        endpoint: Option<String>,
    },
    /// Data migration / transform / backup job control (010).
    Job {
        #[command(subcommand)]
        action: JobAction,
        #[arg(long)]
        endpoint: Option<String>,
    },
    /// Evacuate / copy / move a container (010).
    Migrate {
        #[arg(long = "from")]
        from: String,
        #[arg(long = "to-node")]
        to_node: Option<String>,
        #[arg(long = "to-namespace")]
        to_namespace: Option<String>,
        #[arg(long = "name")]
        name: Option<String>,
        #[arg(long = "policy", default_value = "copy")]
        policy: String,
        #[arg(long = "strategy", default_value = "live")]
        strategy: String,
        #[arg(long)]
        endpoint: Option<String>,
    },
    /// Rewrite a container into a new incomplete target (010).
    Transform {
        #[arg(long = "from")]
        from: String,
        #[arg(long = "rewrite")]
        rewrite: String,
        #[arg(long = "to-type")]
        to_type: Option<String>,
        #[arg(long = "mapping-file")]
        mapping_file: Option<PathBuf>,
        #[arg(long = "swap", default_value_t = true)]
        swap: bool,
        #[arg(long = "no-swap")]
        no_swap: bool,
        #[arg(long = "retain-source", default_value_t = false)]
        retain_source: bool,
        #[arg(long)]
        endpoint: Option<String>,
    },
    /// Snapshot backup job (010 → 013).
    Backup {
        #[arg(long = "namespace")]
        namespace: Option<String>,
        #[arg(long = "container")]
        container: Option<String>,
        #[arg(long)]
        pitr: bool,
        #[arg(long)]
        endpoint: Option<String>,
    },
    /// Restore from snapshot (010 → 013).
    Restore {
        #[arg(long = "snapshot")]
        snapshot: String,
        #[arg(long = "pitr")]
        pitr: Option<String>,
        #[arg(long = "namespace")]
        namespace: Option<String>,
        #[arg(long = "key-ref")]
        key_ref: Option<String>,
        #[arg(long)]
        endpoint: Option<String>,
    },
    /// Query-processing counters (008 FR-006 producer side).
    QueryStats {
        #[arg(long)]
        endpoint: Option<String>,
    },
    /// Print admin-http UI paths (009).
    Ui {
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        endpoint: String,
    },
    /// Kafka / syslog ingest control (009).
    Ingest {
        #[command(subcommand)]
        action: IngestAction,
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        endpoint: String,
        /// Bearer token (or set `SPACESTORAGE_TOKEN`).
        #[arg(long)]
        token: Option<String>,
    },
    /// L0 creatable workflow (full v1).
    L0 {
        #[command(subcommand)]
        action: L0Action,
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        endpoint: String,
    },
    /// Legal-hold / GDPR erase (full v1).
    Legal {
        #[command(subcommand)]
        action: LegalAction,
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        endpoint: String,
    },
    /// Named CDC streams (full v1).
    Cdc {
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        endpoint: String,
    },
    /// Planetary compositions (full v1).
    Composition {
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        endpoint: String,
    },
    /// Billing estimate (no invoicing).
    Billing {
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        endpoint: String,
    },
    /// External KMS / master provider status.
    Kms {
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        endpoint: String,
    },
    /// Describe cluster / namespace controllers (006).
    Controllers {
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        endpoint: String,
        #[command(subcommand)]
        voters: Option<ControllersVoters>,
    },
    /// Raft status for cluster or namespace group (006).
    RaftStatus {
        #[arg(long, default_value = "cluster")]
        group: String,
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        endpoint: String,
    },
    /// List namespaces from cluster-applied tenancy state.
    Namespaces {
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        endpoint: String,
        #[arg(long, default_value = "table")]
        output: String,
    },
    Namespace {
        #[command(subcommand)]
        action: NamespaceAction,
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        endpoint: String,
    },
    Quotas {
        #[command(subcommand)]
        action: QuotasAction,
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        endpoint: String,
    },
    Roles {
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        endpoint: String,
    },
    /// Mint a one-time join token (011).
    JoinToken {
        #[command(subcommand)]
        action: JoinTokenAction,
    },
    /// Show membership roster (011).
    Membership {
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        endpoint: String,
        #[arg(long, default_value = "json")]
        output: String,
    },
    /// Committed replica list + plan for one container (029).
    #[command(name = "replica-set")]
    ReplicaSet {
        #[arg(long)]
        namespace: String,
        #[arg(long)]
        container: String,
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        endpoint: String,
    },
    /// Start replica drain for one member on a container (029).
    #[command(name = "replica-drain")]
    ReplicaDrain {
        #[arg(long)]
        namespace: String,
        #[arg(long)]
        container: String,
        #[arg(long = "node-id")]
        node_id: String,
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        endpoint: String,
    },
    /// Drain all replicas on a host across containers (029).
    #[command(name = "replica-drain-member")]
    ReplicaDrainMember {
        #[arg(long = "node-id")]
        node_id: String,
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        endpoint: String,
    },
    /// Cancel replica drain when member is still in the list (029).
    #[command(name = "replica-undrain")]
    ReplicaUndrain {
        #[arg(long)]
        namespace: String,
        #[arg(long)]
        container: String,
        #[arg(long = "node-id")]
        node_id: String,
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        endpoint: String,
    },
    /// Replica list + plan status (029).
    #[command(name = "replica-drain-status")]
    ReplicaDrainStatus {
        #[arg(long)]
        namespace: String,
        #[arg(long)]
        container: String,
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        endpoint: String,
    },
    /// Superset or drop replica set (029).
    #[command(name = "replica-set-change")]
    ReplicaSetChange {
        #[arg(long)]
        namespace: String,
        #[arg(long)]
        container: String,
        #[arg(long, value_delimiter = ',')]
        replicas: Vec<String>,
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        endpoint: String,
    },
    /// Rebalance onto an explicit target replica set (029).
    #[command(name = "rebalance")]
    Rebalance {
        #[arg(long)]
        namespace: String,
        #[arg(long)]
        container: String,
        #[arg(long, value_delimiter = ',')]
        target: Vec<String>,
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        endpoint: String,
    },
    /// Cancel an active rebalance plan (029).
    #[command(name = "rebalance-cancel")]
    RebalanceCancel {
        #[arg(long)]
        namespace: String,
        #[arg(long)]
        container: String,
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        endpoint: String,
    },
    /// Alias for replica-drain-status during rebalance (029).
    #[command(name = "rebalance-status")]
    RebalanceStatus {
        #[arg(long)]
        namespace: String,
        #[arg(long)]
        container: String,
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        endpoint: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum JoinTokenAction {
    Mint {
        #[arg(long)]
        name: String,
        /// TTL in seconds (default 43200 = 12h). Range 3600–259200.
        #[arg(long)]
        ttl_secs: Option<u64>,
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        endpoint: String,
        #[arg(long, default_value = "json")]
        output: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum NamespaceAction {
    Create {
        name: String,
    },
    Rename {
        name: String,
        new_name: String,
    },
    Delete {
        name: String,
        #[arg(long)]
        cascade: bool,
    },
    Describe {
        name: String,
        #[arg(long, default_value = "table")]
        output: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum QuotasAction {
    Set {
        name: String,
        #[arg(long)]
        bytes: Option<u64>,
        #[arg(long)]
        objects: Option<u64>,
        #[arg(long)]
        connections: Option<u64>,
        #[arg(long = "ops-per-sec")]
        ops_per_sec: Option<u64>,
    },
}

#[derive(Subcommand, Debug)]
pub enum ControllersVoters {
    Replace {
        #[arg(long)]
        group: String,
        #[arg(long)]
        from: String,
        #[arg(long)]
        to: String,
    },
    Grow {
        #[arg(long)]
        group: String,
        #[arg(long)]
        add: Vec<String>,
    },
    Shrink {
        #[arg(long)]
        group: String,
        #[arg(long)]
        remove: Vec<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum IngestAction {
    Kafka {
        #[command(subcommand)]
        action: IngestKafkaAction,
    },
    /// Prints that syslog bind is node entrypoint config (does not bind a port).
    Syslog,
}

#[derive(Subcommand, Debug)]
pub enum IngestKafkaAction {
    List,
    Add {
        #[arg(long)]
        namespace: String,
        #[arg(long)]
        container: String,
        #[arg(long)]
        brokers: String,
        #[arg(long)]
        topic: String,
        #[arg(long)]
        group: String,
        #[arg(long, default_value = "raw")]
        format: String,
        #[arg(long)]
        name: Option<String>,
    },
    Delete {
        id: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum JobsAction {
    Wait { id: String },
    Cancel { id: String },
}

#[derive(Subcommand, Debug)]
pub enum JobAction {
    List,
    Status { id: String },
    Cancel { id: String },
    Resume { id: String },
}

#[derive(Subcommand, Debug)]
pub enum L0Action {
    Create {
        #[arg(long)]
        namespace: String,
        #[arg(long)]
        name: String,
        #[arg(long = "type")]
        type_name: String,
    },
    Get {
        #[arg(long)]
        namespace: String,
        #[arg(long)]
        name: String,
    },
    List,
}

#[derive(Subcommand, Debug)]
pub enum LegalAction {
    Hold {
        #[arg(long)]
        namespace: String,
        #[arg(long)]
        container: String,
        #[arg(long)]
        reason: String,
        #[arg(long)]
        key: Option<String>,
    },
    Erase {
        #[arg(long)]
        namespace: String,
        #[arg(long)]
        container: String,
        #[arg(long)]
        key: String,
    },
}
