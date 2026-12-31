//! Multi-process `spacestoraged` cluster.
//!
//! The node count is the length of the [`NodePlan`] list the suite passes.
//! Nothing here assumes a triple. Each plan gets its own temp data directory,
//! admin-http port, internode port, and replication port. Join plans name a
//! seed that is already running in this cluster and may carry a one-time join
//! token minted by that seed.
//!
//! Admin calls use `Authorization: Bearer` with the shared `admin.token` file.
//! That is the same token `POST /v1/auth/login` accepts; the admin handler
//! treats the file token as cluster-admin without a session cookie.

use serde_json::Value;
use spacestorage_commit::failpoint::site as commit_failpoint_site;
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

/// A debug boot (membership join + control-plane open) is seconds; this only
/// guards a hang.
pub const BOOT_TIMEOUT: Duration = Duration::from_secs(120);
/// `AdmitMember` / `SetVoters` block inside openraft learner catch-up.
pub const ADMIN_TIMEOUT: Duration = Duration::from_secs(120);

const ADMIN_TOKEN: &str = "operational-cluster-admin-token";

/// Extra limit-test wiring outside the main `protocol_limits_snippet` (`031` US7).
#[derive(Debug, Clone, Default)]
pub struct ProtocolLimitLabOptions {
    pub protocols_snippet: String,
    pub extra_entrypoints: String,
}

/// Fabric / Prometheus options for transport tests (`031` US6`).
#[derive(Debug, Clone, Default)]
pub struct TransportLabOptions {
    pub allow_plaintext_internode_lab_override: bool,
    /// PEM paths written into internode/replication `tls { }` blocks.
    pub internode_tls: Option<(String, String)>,
    /// PEM paths written into tenant listener `tls { }` blocks (Redis, S3, …).
    pub tenant_tls: Option<(String, String)>,
    pub with_prometheus: bool,
    /// Optional `protocols { ... }` block for limit tests (`031` US7`), inserted before `keys`.
    pub protocol_limits_snippet: Option<String>,
    /// Optional extra entrypoint blocks after `mongodb` (e.g. ClickHouse HTTP).
    pub extra_entrypoints: String,
}

/// Lab harness: `production_profile` without TLS still uses plaintext fabric; arm the
/// override so `validate_transport_security` does not refuse startup (`031` CC-007).
pub fn lab_transport_for_production_profile(production_profile: bool) -> TransportLabOptions {
    TransportLabOptions {
        allow_plaintext_internode_lab_override: production_profile,
        ..TransportLabOptions::default()
    }
}

/// One daemon in the cluster. `seed` is the name of a node already started
/// by this [`Cluster`]; its internode address is written into `seeds`.
#[derive(Debug, Clone)]
pub struct NodePlan {
    pub name: String,
    pub az: String,
    pub bootstrap: bool,
    pub seed: Option<String>,
    pub join_token: Option<String>,
    /// When true, config emits `cluster { production_profile on; }` (`031`).
    /// Independent of `commit_path_production` on the daemon seam.
    pub production_profile: bool,
    pub transport: TransportLabOptions,
    pub limit_lab: ProtocolLimitLabOptions,
}

pub struct Cluster {
    root: PathBuf,
    admin_token_path: PathBuf,
    join_secret_path: PathBuf,
    master_key_path: PathBuf,
    nodes: Vec<RunningNode>,
}

struct RunningNode {
    name: String,
    child: Option<Child>,
    fabric_tls: bool,
    admin: SocketAddr,
    internode: SocketAddr,
    replication: SocketAddr,
    redis: SocketAddr,
    postgresql: SocketAddr,
    cassandra: SocketAddr,
    s3: SocketAddr,
    webdav: SocketAddr,
    mongodb: SocketAddr,
    prometheus: Option<SocketAddr>,
    data_dir: PathBuf,
    config_path: PathBuf,
    log_path: PathBuf,
    root: PathBuf,
    incarnation: u32,
    process_env: BTreeMap<String, String>,
}

#[derive(Debug)]
pub struct Reply {
    pub status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Reply {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    pub fn set_cookie(&self, name: &str) -> Option<String> {
        let prefix = format!("{name}=");
        for (key, value) in &self.headers {
            if !key.eq_ignore_ascii_case("set-cookie") {
                continue;
            }
            if let Some(rest) = value.strip_prefix(&prefix) {
                let token = rest.split(';').next().unwrap_or("").trim();
                if !token.is_empty() {
                    return Some(token.to_string());
                }
            }
        }
        None
    }
}

impl Cluster {
    /// Prepare shared secret files under `root`. The bootstrap daemon writes
    /// the join secret into `join.secret` when it starts; joiners must start
    /// after that node is ready so they read the same bytes.
    pub fn create(root: &Path) -> Self {
        let admin_token_path = root.join("admin.token");
        fs::write(&admin_token_path, format!("{ADMIN_TOKEN}\n")).expect("write admin token");
        Self {
            root: root.to_path_buf(),
            admin_token_path,
            join_secret_path: root.join("join.secret"),
            master_key_path: root.join("master.key"),
            nodes: Vec::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_alive(&self, index: usize) -> bool {
        self.nodes[index].child.is_some()
    }

    pub fn admin_token(&self) -> &str {
        ADMIN_TOKEN
    }

    /// Decoded join secret bytes written by the bootstrap daemon (`join.secret`).
    pub fn join_secret(&self) -> Vec<u8> {
        let text = fs::read_to_string(&self.join_secret_path)
            .unwrap_or_else(|e| panic!("read {}: {e}", self.join_secret_path.display()));
        let trimmed = text.trim();
        if trimmed.len() % 2 == 0 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
            let mut out = Vec::with_capacity(trimmed.len() / 2);
            let bytes = trimmed.as_bytes();
            for pair in bytes.chunks(2) {
                let hi = (pair[0] as char).to_digit(16).expect("hex hi") as u8;
                let lo = (pair[1] as char).to_digit(16).expect("hex lo") as u8;
                out.push((hi << 4) | lo);
            }
            out
        } else {
            trimmed.as_bytes().to_vec()
        }
    }

    /// Start every plan in order. A join plan's `seed` must already be in the
    /// list (an earlier plan). Returns the index of each started node.
    pub fn spawn_all(&mut self, plans: &[NodePlan]) -> Vec<usize> {
        plans.iter().map(|plan| self.spawn(plan)).collect()
    }

    /// Copy `snapshot` into a fresh node data directory, then start it (`030` SC-006).
    pub fn spawn_with_prefilled_data(&mut self, plan: &NodePlan, snapshot: &Path) -> usize {
        let index = self.spawn(plan);
        if let Some(child) = self.nodes[index].child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
            self.nodes[index].child = None;
        }
        let target = self.data_dir(index).to_path_buf();
        if target.exists() {
            fs::remove_dir_all(&target).expect("clear placeholder data dir");
        }
        copy_dir_recursive(snapshot, &target);
        self.nodes[index].spawn_child();
        index
    }

    /// Start one node. Returns its index in this cluster.
    pub fn spawn(&mut self, plan: &NodePlan) -> usize {
        let ports = [
            free_port(),
            free_port(),
            free_port(),
            free_port(),
            free_port(),
            free_port(),
            free_port(),
            free_port(),
            free_port(),
            free_port(),
        ];
        let node_root = self.root.join(&plan.name);
        fs::create_dir_all(&node_root).expect("node root");
        let data_dir = node_root.join("data");
        fs::create_dir_all(&data_dir).expect("data dir");
        if let Some(token) = plan.join_token.as_deref() {
            fs::write(node_root.join("join.token"), format!("{token}\n")).expect("join token");
        }
        let seed = plan.seed.as_ref().map(|name| {
            let seed = self
                .nodes
                .iter()
                .find(|node| node.name == *name)
                .unwrap_or_else(|| panic!("join seed {name} is not running"));
            (name.clone(), seed.internode.port())
        });
        let config_path = node_root.join("node.conf");
        let text = config_text(
            plan,
            &data_dir,
            &self.admin_token_path,
            &self.join_secret_path,
            &self.master_key_path,
            &node_root.join("join.token"),
            &ports,
            seed.as_ref().map(|(name, port)| (name.as_str(), *port)),
        );
        fs::write(&config_path, text).expect("write node config");
        let mut node = RunningNode {
            name: plan.name.clone(),
            child: None,
            fabric_tls: plan.transport.internode_tls.is_some(),
            admin: SocketAddr::from(([127, 0, 0, 1], ports[0])),
            internode: SocketAddr::from(([127, 0, 0, 1], ports[1])),
            replication: SocketAddr::from(([127, 0, 0, 1], ports[2])),
            redis: SocketAddr::from(([127, 0, 0, 1], ports[3])),
            postgresql: SocketAddr::from(([127, 0, 0, 1], ports[4])),
            cassandra: SocketAddr::from(([127, 0, 0, 1], ports[5])),
            s3: SocketAddr::from(([127, 0, 0, 1], ports[6])),
            webdav: SocketAddr::from(([127, 0, 0, 1], ports[7])),
            mongodb: SocketAddr::from(([127, 0, 0, 1], ports[8])),
            prometheus: if plan.transport.with_prometheus {
                Some(SocketAddr::from(([127, 0, 0, 1], ports[9])))
            } else {
                None
            },
            data_dir,
            config_path,
            log_path: PathBuf::new(),
            root: node_root,
            incarnation: 0,
            process_env: BTreeMap::new(),
        };
        node.spawn_child();
        self.nodes.push(node);
        self.nodes.len() - 1
    }

    /// Extra environment variables passed to the next spawn/restart of `index`.
    pub fn set_daemon_env(&mut self, index: usize, key: &str, value: &str) {
        self.nodes[index]
            .process_env
            .insert(key.to_string(), value.to_string());
    }

    pub fn name(&self, index: usize) -> &str {
        &self.nodes[index].name
    }

    pub fn index_of(&self, name: &str) -> usize {
        self.nodes
            .iter()
            .position(|node| node.name == name)
            .unwrap_or_else(|| panic!("no node named {name}"))
    }

    pub fn admin(&self, index: usize) -> Admin {
        Admin {
            addr: self.nodes[index].admin,
            bearer: ADMIN_TOKEN.to_string(),
        }
    }

    pub fn admin_addr(&self, index: usize) -> SocketAddr {
        self.nodes[index].admin
    }

    pub fn internode_address(&self, index: usize) -> String {
        self.fabric_address(index, |node| node.internode)
    }

    pub fn replication_address(&self, index: usize) -> String {
        self.fabric_address(index, |node| node.replication)
    }

    fn fabric_address(&self, index: usize, pick: impl Fn(&RunningNode) -> SocketAddr) -> String {
        let node = &self.nodes[index];
        let addr = pick(node);
        let base = format!("{}:{}", addr.ip(), addr.port());
        if node.fabric_tls {
            format!("tls://{base}")
        } else {
            base
        }
    }

    pub fn redis_addr(&self, index: usize) -> SocketAddr {
        self.nodes[index].redis
    }

    pub fn postgresql_addr(&self, index: usize) -> SocketAddr {
        self.nodes[index].postgresql
    }

    pub fn cassandra_addr(&self, index: usize) -> SocketAddr {
        self.nodes[index].cassandra
    }

    pub fn s3_addr(&self, index: usize) -> SocketAddr {
        self.nodes[index].s3
    }

    pub fn webdav_addr(&self, index: usize) -> SocketAddr {
        self.nodes[index].webdav
    }

    pub fn mongodb_addr(&self, index: usize) -> SocketAddr {
        self.nodes[index].mongodb
    }

    pub fn daemon_pid(&self, index: usize) -> u32 {
        self.nodes[index]
            .child
            .as_ref()
            .expect("daemon running")
            .id()
    }

    /// Suspend the daemon process without restarting it (`SIGSTOP`). Used to
    /// force a failover while preserving the old leader's in-memory Raft role.
    pub fn sigstop(&self, index: usize) {
        let pid = self.daemon_pid(index);
        let status = Command::new("kill")
            .args(["-STOP", &pid.to_string()])
            .status()
            .expect("kill -STOP");
        assert!(status.success(), "kill -STOP {pid} failed: {status:?}");
    }

    /// Resume a process suspended by [`Self::sigstop`] (`SIGCONT`).
    pub fn sigcont(&self, index: usize) {
        let pid = self.daemon_pid(index);
        let status = Command::new("kill")
            .args(["-CONT", &pid.to_string()])
            .status()
            .expect("kill -CONT");
        assert!(status.success(), "kill -CONT {pid} failed: {status:?}");
    }

    pub fn prometheus_addr(&self, index: usize) -> SocketAddr {
        self.nodes[index]
            .prometheus
            .unwrap_or_else(|| panic!("node {} has no prometheus entrypoint", self.nodes[index].name))
    }

    pub fn data_dir(&self, index: usize) -> &Path {
        &self.nodes[index].data_dir
    }

    /// `{data_dir}/raft/cluster/log.jsonl`, the persisted cluster Raft log.
    pub fn raft_log_text(&self, index: usize) -> String {
        let path = self.nodes[index]
            .data_dir
            .join("raft")
            .join("cluster")
            .join("log.jsonl");
        fs::read_to_string(path).unwrap_or_default()
    }

    /// Seed the fast-start `definitions.jsonl` cache on one node. A line here
    /// has no authority and must never create a container (`030` FR-012).
    pub fn seed_cached_definition(&self, index: usize, namespace: &str, name: &str) {
        let id = spacestorage_types::container_id_for(namespace, name);
        let line = serde_json::json!({
            "id": id.to_string(),
            "namespace": namespace,
            "name": name,
            "model": "kv_store",
            "mode": "persistent",
            "type_name": "kv_store",
            "schema": null,
            "multi_active": false,
            "encryption": null,
            "key_ref": null,
            "quorum_domain": "lab",
            "definition": {
                "type_name": "kv_store",
                "mode": "Persistent",
                "multi_active": false,
                "schema": null,
            },
        });
        let dir = self.nodes[index].data_dir.join("catalog");
        fs::create_dir_all(&dir).expect("create catalog dir");
        fs::write(dir.join("definitions.jsonl"), format!("{line}\n"))
            .expect("write definitions.jsonl cache");
    }

    /// Create a committed container through the console endpoint on node 0,
    /// then wait until each listed node projects the committed definition.
    pub fn create_committed_container(
        &mut self,
        namespace: &str,
        name: &str,
        type_name: &str,
        sync_nodes: &[usize],
    ) {
        self.create_committed_container_with_mode(namespace, name, type_name, None, sync_nodes);
    }

    /// Create a committed container with an explicit storage mode (`memory`,
    /// `persistent`, `hybrid`), then wait for projection on each listed node.
    pub fn create_committed_container_with_mode(
        &mut self,
        namespace: &str,
        name: &str,
        type_name: &str,
        mode: Option<&str>,
        sync_nodes: &[usize],
    ) {
        let admin = self.admin(0);
        admin.console_create_with_mode(namespace, name, type_name, mode);
        for &index in sync_nodes {
            self.wait_container_described(index, namespace, name);
        }
    }

    /// Poll one node's `namespace_describe` until the committed container is
    /// projected into that node's local catalog.
    pub fn wait_container_absent(
        &self,
        index: usize,
        namespace: &str,
        container: &str,
    ) {
        let deadline = Instant::now() + ADMIN_TIMEOUT;
        let mut last = String::new();
        loop {
            match self.admin(index).try_namespace_describe(namespace) {
                Ok(body) => {
                    let described = body["containers"].as_array().is_some_and(|rows| {
                        rows.iter()
                            .any(|row| row["name"].as_str() == Some(container))
                    });
                    if !described {
                        return;
                    }
                    last = format!("container {container} still present in {body}");
                }
                Err(error) => last = error,
            }
            if Instant::now() > deadline {
                self.panic_with_logs(&format!(
                    "{} still describes {namespace}/{container}: {last}",
                    self.name(index)
                ));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    pub fn wait_container_described(
        &self,
        index: usize,
        namespace: &str,
        container: &str,
    ) -> Value {
        let deadline = Instant::now() + ADMIN_TIMEOUT;
        let mut last = String::new();
        loop {
            match self.admin(index).try_namespace_describe(namespace) {
                Ok(body) => {
                    let described = body["containers"].as_array().is_some_and(|rows| {
                        rows.iter()
                            .any(|row| row["name"].as_str() == Some(container))
                    });
                    if described {
                        return body;
                    }
                    last = format!("container {container} absent from {body}");
                }
                Err(error) => last = error,
            }
            if Instant::now() > deadline {
                self.panic_with_logs(&format!(
                    "{} never described committed container {namespace}/{container}: {last}",
                    self.name(index)
                ));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// `{data_dir}/raft/cluster/openraft/openraft_log.json`, the file
    /// `MemLogStore::with_persist_dir` loads on `ControlPlane::open_existing`.
    pub fn openraft_log(&self, index: usize) -> PathBuf {
        self.nodes[index]
            .data_dir
            .join("raft")
            .join("cluster")
            .join("openraft")
            .join("openraft_log.json")
    }

    pub fn log_text(&self, index: usize) -> String {
        fs::read_to_string(&self.nodes[index].log_path).unwrap_or_default()
    }

    fn stop_all_daemons(&mut self) {
        for node in &mut self.nodes {
            if let Some(child) = node.child.as_mut() {
                let _ = child.kill();
                let _ = child.wait();
                node.child = None;
            }
        }
    }

    pub fn panic_with_logs(&self, message: &str) -> ! {
        let mut logs = String::new();
        for node in &self.nodes {
            let text = fs::read_to_string(&node.log_path).unwrap_or_default();
            logs.push_str(&format!(
                "\n--- {} log ({}) ---\n{}",
                node.name,
                node.log_path.display(),
                tail_log(&text)
            ));
        }
        panic!("{message}{logs}");
    }

    fn poll_ready_until(&mut self, index: usize, deadline: Instant) -> bool {
        let admin = self.nodes[index].admin;
        let name = self.nodes[index].name.clone();
        loop {
            if let Some(status) = self.exited(index) {
                self.stop_all_daemons();
                self.panic_with_logs(&format!("{name} exited before ready: {status:?}"));
            }
            if let Ok(reply) = get(admin, "/v1/health/ready") {
                if reply.status == 200 && reply.text().contains("\"ready\"") {
                    return true;
                }
            }
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    pub fn wait_ready(&mut self, index: usize) {
        let name = self.nodes[index].name.clone();
        let deadline = Instant::now() + BOOT_TIMEOUT;
        if self.poll_ready_until(index, deadline) {
            return;
        }
        self.stop_all_daemons();
        self.panic_with_logs(&format!("{name} did not report ready before the timeout"));
    }

    /// `Child::kill` is SIGKILL on Unix. The exit status must be signal 9.
    pub fn sigkill(&mut self, index: usize) -> ExitStatus {
        let name = self.nodes[index].name.clone();
        let child = self.nodes[index]
            .child
            .as_mut()
            .unwrap_or_else(|| panic!("{name} is not running"));
        child
            .kill()
            .unwrap_or_else(|error| panic!("sigkill {name}: {error}"));
        let status = child
            .wait()
            .unwrap_or_else(|error| panic!("wait {name}: {error}"));
        self.nodes[index].child = None;
        #[cfg(unix)]
        {
            assert_eq!(
                std::os::unix::process::ExitStatusExt::signal(&status),
                Some(9),
                "{name} must die from SIGKILL, got {status:?}\n{}",
                self.log_text(index)
            );
        }
        status
    }

    /// Start the same config, ports, and data directory again. The openraft
    /// directory under `data_dir` is left in place for `open_existing`.
    pub fn restart(&mut self, index: usize) {
        if self.nodes[index].child.is_some() {
            let _ = self.nodes[index].child.as_mut().unwrap().kill();
            let _ = self.nodes[index].child.as_mut().unwrap().wait();
            self.nodes[index].child = None;
        }
        // The killed listener can still own the port for a moment.
        std::thread::sleep(Duration::from_millis(200));
        self.nodes[index].spawn_child();
    }

    pub fn exited(&mut self, index: usize) -> Option<ExitStatus> {
        self.nodes[index]
            .child
            .as_mut()
            .and_then(|child| child.try_wait().expect("wait on the daemon"))
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        for node in &mut self.nodes {
            if let Some(child) = node.child.as_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        // Let the OS release listener ports before the next SERIAL-gated spawn.
        std::thread::sleep(Duration::from_millis(300));
    }
}

impl RunningNode {
    fn spawn_child(&mut self) {
        self.incarnation += 1;
        self.log_path = self
            .root
            .join(format!("daemon-{}-{}.log", self.name, self.incarnation));
        let log_file = File::create(&self.log_path).expect("create the daemon log");
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_spacestoraged"));
        cmd.arg("--config")
            .arg(&self.config_path);
        for (key, value) in &self.process_env {
            cmd.env(key, value);
        }
        let child = cmd
            .stdout(log_file.try_clone().expect("clone the log handle"))
            .stderr(log_file)
            .spawn()
            .expect("spawn the built spacestoraged");
        self.child = Some(child);
    }
}

/// Admin HTTP client for one node's admin-http port.
pub struct Admin {
    addr: SocketAddr,
    bearer: String,
}

impl Admin {
    pub fn op(&self, body: &Value) -> Value {
        let raw = serde_json::to_vec(body).expect("admin op json");
        let reply = self.post("/v1/admin", &raw, ADMIN_TIMEOUT);
        assert_eq!(
            reply.status,
            200,
            "POST /v1/admin {} → {} {}",
            body,
            reply.status,
            reply.text()
        );
        reply.json()
    }

    pub fn membership(&self) -> Value {
        self.op(&serde_json::json!({"op": "membership"}))
    }

    pub fn raft_status(&self) -> Value {
        self.op(&serde_json::json!({"op": "raft_status", "group": "cluster"}))
    }

    pub fn voter_ids(&self) -> Vec<String> {
        self.raft_status()["voters"]
            .as_array()
            .unwrap_or(&Vec::new())
            .iter()
            .filter_map(|value| value.as_str().map(str::to_string))
            .collect()
    }

    pub fn learner_ids(&self) -> Vec<String> {
        self.raft_status()["learners"]
            .as_array()
            .unwrap_or(&Vec::new())
            .iter()
            .filter_map(|value| value.as_str().map(str::to_string))
            .collect()
    }

    /// Count admitted roster members with `voter: true` vs `false` (029 FR-011).
    pub fn membership_voter_counts(&self) -> (usize, usize) {
        let members = self.membership()["members"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let mut voters = 0usize;
        let mut learners = 0usize;
        for member in members {
            if member["voter"].as_bool() == Some(true) {
                voters += 1;
            } else {
                learners += 1;
            }
        }
        (voters, learners)
    }

    pub fn commit_index(&self) -> u64 {
        self.raft_status()["commit_index"].as_u64().unwrap_or(0)
    }

    pub fn namespace_names(&self) -> Vec<String> {
        self.try_namespace_names()
            .unwrap_or_else(|error| panic!("namespace_list failed: {error}"))
    }

    /// `NamespaceList` that reports HTTP and connection failures to the caller.
    pub fn try_namespace_names(&self) -> Result<Vec<String>, String> {
        let raw = serde_json::to_vec(&serde_json::json!({"op": "namespace_list"}))
            .map_err(|error| error.to_string())?;
        let reply = self.try_post("/v1/admin", &raw, Duration::from_secs(10))?;
        if reply.status != 200 {
            return Err(format!("{} {}", reply.status, reply.text()));
        }
        let body = reply.json();
        Ok(body["namespaces"]
            .as_array()
            .unwrap_or(&Vec::new())
            .iter()
            .filter_map(|row| {
                row.get("name")
                    .and_then(|name| name.as_str())
                    .map(str::to_string)
            })
            .collect())
    }

    pub fn namespace_create(&self, name: &str) -> Value {
        self.op(&serde_json::json!({"op": "namespace_create", "name": name}))
    }

    /// `GET /v1/cluster/leadership` (`031` INV-002).
    pub fn leadership(&self) -> Result<Value, String> {
        let reply = self.get_with_bearer("/v1/cluster/leadership", &self.bearer);
        if !(200..300).contains(&reply.status) {
            return Err(format!("{} {}", reply.status, reply.text()));
        }
        Ok(reply.json())
    }

    /// `AdminOp::VersionLogPage` (`031` INV-005).
    pub fn version_log_page(&self, after_line: Option<u64>, limit: u32) -> Value {
        self.op(&serde_json::json!({
            "op": "version_log_page",
            "after_line": after_line,
            "limit": limit,
        }))
    }

    /// `GET /v1/ui/namespaces/{name}` with limit/cursor pagination.
    pub fn ui_namespace_detail_page(
        &self,
        name: &str,
        limit: u32,
        cursor: Option<&str>,
    ) -> Result<Value, String> {
        let session = self.login_session();
        let cursor_q = cursor
            .map(|c| format!("&cursor={c}"))
            .unwrap_or_default();
        let path = format!("/v1/ui/namespaces/{name}?limit={limit}{cursor_q}");
        let reply = self.get_with_bearer(&path, &session);
        if reply.status != 200 {
            return Err(format!("{} {}", reply.status, reply.text()));
        }
        Ok(reply.json())
    }

    pub fn try_namespace_create(&self, name: &str) -> Result<Reply, String> {
        self.try_op(&serde_json::json!({"op": "namespace_create", "name": name}))
    }

    pub fn admit_member(
        &self,
        node_id: &str,
        node_name: &str,
        internodes_address: &str,
        replication_address: &str,
        quorum_domain: &str,
    ) -> Value {
        self.admit_member_with_labels(
            node_id,
            node_name,
            internodes_address,
            replication_address,
            quorum_domain,
            None,
        )
    }

    pub fn admit_member_with_labels(
        &self,
        node_id: &str,
        node_name: &str,
        internodes_address: &str,
        replication_address: &str,
        quorum_domain: &str,
        labels: Option<&serde_json::Value>,
    ) -> Value {
        let mut body = serde_json::json!({
            "op": "admit_member",
            "node_id": node_id,
            "node_name": node_name,
            "internodes_address": internodes_address,
            "replication_address": replication_address,
            "quorum_domain": quorum_domain,
        });
        if let Some(labels) = labels {
            body["labels"] = labels.clone();
        }
        self.op(&body)
    }

    /// Raw `/metrics` exposition (`030` phase-10 observability tests).
    pub fn metrics_text(&self) -> String {
        let head = "GET /metrics HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n";
        send(self.addr, head, b"", ADMIN_TIMEOUT)
            .unwrap_or_else(|error| panic!("GET /metrics to {} failed: {error}", self.addr))
            .text()
    }

    pub fn set_voters(&self, voters: &[String]) -> Value {
        self.op(&serde_json::json!({"op": "set_voters", "voters": voters}))
    }

    /// `POST /v1/admin` without asserting HTTP 200 (029 replica ops).
    pub fn try_op(&self, body: &Value) -> Result<Reply, String> {
        let raw = serde_json::to_vec(body).map_err(|e| e.to_string())?;
        self.try_post("/v1/admin", &raw, ADMIN_TIMEOUT)
    }

    pub fn replica_drain_status(&self, namespace: &str, container: &str) -> Result<Value, String> {
        let reply = self.try_op(&serde_json::json!({
            "op": "replica_drain_status",
            "namespace": namespace,
            "container": container,
        }))?;
        if reply.status != 200 {
            return Err(format!("{} {}", reply.status, reply.text()));
        }
        Ok(reply.json())
    }

    pub fn replica_drain(
        &self,
        namespace: &str,
        container: &str,
        node_id: &str,
    ) -> Result<Value, String> {
        let reply = self.try_op(&serde_json::json!({
            "op": "replica_drain",
            "namespace": namespace,
            "container": container,
            "node_id": node_id,
        }))?;
        if reply.status != 200 {
            return Err(format!("{} {}", reply.status, reply.text()));
        }
        Ok(reply.json())
    }

    pub fn replica_undrain(
        &self,
        namespace: &str,
        container: &str,
        node_id: &str,
    ) -> Result<Value, String> {
        let reply = self.try_op(&serde_json::json!({
            "op": "replica_undrain",
            "namespace": namespace,
            "container": container,
            "node_id": node_id,
        }))?;
        if reply.status != 200 {
            return Err(format!("{} {}", reply.status, reply.text()));
        }
        Ok(reply.json())
    }

    pub fn replica_set_change(
        &self,
        namespace: &str,
        container: &str,
        replicas: &[String],
    ) -> Result<Value, String> {
        let reply = self.try_op(&serde_json::json!({
            "op": "replica_set_change",
            "namespace": namespace,
            "container": container,
            "replicas": replicas,
        }))?;
        if reply.status != 200 {
            return Err(format!("{} {}", reply.status, reply.text()));
        }
        Ok(reply.json())
    }

    pub fn replica_rebalance(
        &self,
        namespace: &str,
        container: &str,
        target: &[String],
    ) -> Result<Value, String> {
        let reply = self.try_op(&serde_json::json!({
            "op": "replica_rebalance",
            "namespace": namespace,
            "container": container,
            "target": target,
        }))?;
        if reply.status != 200 {
            return Err(format!("{} {}", reply.status, reply.text()));
        }
        Ok(reply.json())
    }

    pub fn replica_rebalance_cancel(
        &self,
        namespace: &str,
        container: &str,
    ) -> Result<Value, String> {
        let reply = self.try_op(&serde_json::json!({
            "op": "replica_rebalance_cancel",
            "namespace": namespace,
            "container": container,
        }))?;
        if reply.status != 200 {
            return Err(format!("{} {}", reply.status, reply.text()));
        }
        Ok(reply.json())
    }

    /// Exchange the file admin token for an HMAC session bearer (`ss1.…`).
    /// Explicit tenant principal for production-profile protocol tests (`031` FR-011).
    pub fn provision_tenant_principal_via_admin(
        &self,
        login: &str,
        password: &str,
        namespace: &str,
    ) {
        let body = serde_json::json!({
            "login": login,
            "password": password,
            "namespace": namespace,
        });
        let raw = serde_json::to_vec(&body).expect("principal json");
        let reply = self.post("/v1/principals", &raw, ADMIN_TIMEOUT);
        assert!(
            (200..300).contains(&reply.status),
            "provision principal → {} {}",
            reply.status,
            reply.text()
        );
    }

    pub fn login_session(&self) -> String {
        let reply = self.post("/v1/auth/login", b"{}", ADMIN_TIMEOUT);
        assert!(
            (200..300).contains(&reply.status),
            "login → {} {}",
            reply.status,
            reply.text()
        );
        reply
            .set_cookie("ss_session")
            .unwrap_or_else(|| panic!("login Set-Cookie missing ss_session: {}", reply.text()))
    }

    pub fn login_session_with_csrf(&self) -> (String, String) {
        let reply = self.post("/v1/auth/login", b"{}", ADMIN_TIMEOUT);
        assert!(
            (200..300).contains(&reply.status),
            "login → {} {}",
            reply.status,
            reply.text()
        );
        let cookie = reply
            .set_cookie("ss_session")
            .unwrap_or_else(|| panic!("login Set-Cookie missing ss_session: {}", reply.text()));
        let csrf = reply
            .json()
            .get("csrf_token")
            .and_then(|v| v.as_str())
            .unwrap_or_else(|| panic!("login JSON missing csrf_token: {}", reply.text()))
            .to_string();
        (cookie, csrf)
    }

    pub fn logout_session_cookie(&self, session_cookie: &str, csrf: &str) -> Reply {
        let head = format!(
            "POST /v1/auth/logout HTTP/1.1\r\nHost: 127.0.0.1\r\n\
             Cookie: ss_session={session_cookie}\r\n\
             Origin: http://127.0.0.1\r\n\
             x-spacestorage-csrf: {csrf}\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n"
        );
        send(self.addr, &head, b"", ADMIN_TIMEOUT)
            .unwrap_or_else(|error| panic!("POST /v1/auth/logout failed: {error}"))
    }

    /// `GET` with an explicit bearer (file token or HMAC session).
    pub fn get_with_bearer(&self, path: &str, bearer: &str) -> Reply {
        let head = format!(
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n\
             Authorization: Bearer {bearer}\r\nConnection: close\r\n\r\n"
        );
        send(self.addr, &head, b"", ADMIN_TIMEOUT)
            .unwrap_or_else(|error| panic!("GET {path} to {} failed: {error}", self.addr))
    }

    pub fn post_with_bearer(&self, path: &str, bearer: &str, body: &[u8]) -> Reply {
        let head = format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n\
             Authorization: Bearer {bearer}\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        send(self.addr, &head, body, ADMIN_TIMEOUT)
            .unwrap_or_else(|error| panic!("POST {path} to {} failed: {error}", self.addr))
    }

    pub fn delete_with_bearer(&self, path: &str, bearer: &str) -> Reply {
        let head = format!(
            "DELETE {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n\
             Authorization: Bearer {bearer}\r\nConnection: close\r\n\r\n"
        );
        send(self.addr, &head, b"", ADMIN_TIMEOUT)
            .unwrap_or_else(|error| panic!("DELETE {path} to {} failed: {error}", self.addr))
    }

    pub fn try_delete_with_bearer(&self, path: &str, bearer: &str) -> Result<Reply, String> {
        let head = format!(
            "DELETE {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n\
             Authorization: Bearer {bearer}\r\nConnection: close\r\n\r\n"
        );
        send(self.addr, &head, b"", ADMIN_TIMEOUT)
            .map_err(|error| format!("DELETE {path} to {} failed: {error}", self.addr))
    }

    pub fn post_with_session(
        &self,
        path: &str,
        cookie: &str,
        csrf: &str,
        body: &[u8],
    ) -> Reply {
        let head = format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n\
             Cookie: ss_session={cookie}\r\n\
             Origin: http://127.0.0.1\r\n\
             x-spacestorage-csrf: {csrf}\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        send(self.addr, &head, body, ADMIN_TIMEOUT)
            .unwrap_or_else(|error| panic!("POST {path} to {} failed: {error}", self.addr))
    }

    pub fn delete_with_session(&self, path: &str, cookie: &str, csrf: &str) -> Reply {
        let head = format!(
            "DELETE {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n\
             Cookie: ss_session={cookie}\r\n\
             Origin: http://127.0.0.1\r\n\
             x-spacestorage-csrf: {csrf}\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n"
        );
        send(self.addr, &head, b"", ADMIN_TIMEOUT)
            .unwrap_or_else(|error| panic!("DELETE {path} to {} failed: {error}", self.addr))
    }

    pub fn password_login_with_csrf(
        &self,
        login: &str,
        password: &str,
    ) -> Result<(String, String), String> {
        let body = serde_json::json!({ "login": login, "password": password });
        let raw = serde_json::to_vec(&body).expect("login json");
        let head = format!(
            "POST /v1/auth/login HTTP/1.1\r\nHost: 127.0.0.1\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            raw.len()
        );
        let reply = send(self.addr, &head, &raw, ADMIN_TIMEOUT)
            .map_err(|error| format!("POST /v1/auth/login to {} failed: {error}", self.addr))?;
        if !(200..300).contains(&reply.status) {
            return Err(format!("{} {}", reply.status, reply.text()));
        }
        let cookie = reply
            .set_cookie("ss_session")
            .ok_or_else(|| format!("login Set-Cookie missing: {}", reply.text()))?;
        let csrf = reply
            .json()
            .get("csrf_token")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .ok_or_else(|| format!("login JSON missing csrf_token: {}", reply.text()))?;
        Ok((cookie, csrf))
    }

    /// `POST /v1/console/query` with UI session + CSRF (`CREATE TABLE` DDL path).
    pub fn console_query_sql(&self, namespace: &str, sql: &str) -> Value {
        let (cookie, csrf) = self.login_session_with_csrf();
        let body = serde_json::json!({
            "namespace": namespace,
            "sql": sql,
        });
        let raw = serde_json::to_vec(&body).expect("console query json");
        let reply = self.post_console_authenticated(&cookie, &csrf, "/v1/console/query", &raw);
        assert_eq!(
            reply.status,
            200,
            "console query → {} {}",
            reply.status,
            reply.text()
        );
        reply.json()
    }

    fn post_console_authenticated(
        &self,
        session_cookie: &str,
        csrf: &str,
        path: &str,
        body: &[u8],
    ) -> Reply {
        let head = format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n\
             Cookie: ss_session={session_cookie}\r\n\
             Authorization: Bearer {}\r\n\
             Origin: http://127.0.0.1\r\n\
             x-spacestorage-csrf: {csrf}\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            self.bearer,
            body.len()
        );
        send(self.addr, &head, body, ADMIN_TIMEOUT)
            .unwrap_or_else(|error| panic!("POST {path} to {} failed: {error}", self.addr))
    }

    pub fn l0_create(&self, namespace: &str, name: &str, type_name: &str) -> Value {
        let body = serde_json::json!({
            "namespace": namespace,
            "name": name,
            "type_name": type_name,
        });
        let raw = serde_json::to_vec(&body).expect("l0 create json");
        let reply = self.post("/v1/l0/containers", &raw, ADMIN_TIMEOUT);
        assert!(
            (200..300).contains(&reply.status),
            "l0 create → {} {}",
            reply.status,
            reply.text()
        );
        reply.json()
    }

    /// `POST /v1/console/containers` without asserting success.
    pub fn try_console_create(
        &self,
        namespace: &str,
        name: &str,
        type_name: &str,
    ) -> Result<Reply, String> {
        self.try_console_create_with_mode(namespace, name, type_name, None)
    }

    /// `POST /v1/console/containers` with an explicit storage mode.
    pub fn try_console_create_with_mode(
        &self,
        namespace: &str,
        name: &str,
        type_name: &str,
        mode: Option<&str>,
    ) -> Result<Reply, String> {
        let mut body = serde_json::json!({
            "namespace": namespace,
            "name": name,
            "type": type_name,
        });
        if let Some(mode) = mode {
            body["mode"] = serde_json::Value::String(mode.to_string());
        }
        let raw = serde_json::to_vec(&body).map_err(|error| error.to_string())?;
        self.try_post("/v1/console/containers", &raw, ADMIN_TIMEOUT)
    }

    /// Create a container through the console endpoint (`030` committed path).
    pub fn console_create(&self, namespace: &str, name: &str, type_name: &str) -> Value {
        self.console_create_with_mode(namespace, name, type_name, None)
    }

    /// Create a container with an explicit storage mode (`memory`/`persistent`/`hybrid`).
    pub fn console_create_with_mode(
        &self,
        namespace: &str,
        name: &str,
        type_name: &str,
        mode: Option<&str>,
    ) -> Value {
        let reply = self
            .try_console_create_with_mode(namespace, name, type_name, mode)
            .unwrap_or_else(|error| panic!("console create failed: {error}"));
        assert_eq!(
            reply.status,
            201,
            "POST /v1/console/containers {namespace}/{name} → {} {}",
            reply.status,
            reply.text()
        );
        reply.json()
    }

    pub fn try_namespace_describe(&self, name: &str) -> Result<Value, String> {
        let reply = self.try_op(&serde_json::json!({
            "op": "namespace_describe",
            "name": name,
        }))?;
        if reply.status != 200 {
            return Err(format!("{} {}", reply.status, reply.text()));
        }
        Ok(reply.json())
    }

    pub fn namespace_describe(&self, name: &str) -> Value {
        self.try_namespace_describe(name)
            .unwrap_or_else(|error| panic!("namespace_describe failed: {error}"))
    }

    pub fn l0_get(&self, namespace: &str, name: &str) -> Result<Value, String> {
        let path = format!("/v1/l0/containers/{namespace}/{name}");
        let head = format!(
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n\
             Authorization: Bearer {}\r\nConnection: close\r\n\r\n",
            self.bearer
        );
        let reply = send(self.addr, &head, b"", ADMIN_TIMEOUT)
            .map_err(|error| format!("GET {path}: {error}"))?;
        if !(200..300).contains(&reply.status) {
            return Err(format!("{} {}", reply.status, reply.text()));
        }
        Ok(reply.json())
    }

    /// `JoinTokenMint`. TTL must sit in `[3600, 72h]`.
    pub fn mint_join_token(&self, node_name: &str) -> String {
        let body = self.op(&serde_json::json!({
            "op": "join_token_mint",
            "node_name": node_name,
            "ttl_secs": 3600,
        }));
        body["token"]
            .as_str()
            .unwrap_or_else(|| panic!("join token mint returned no token: {body}"))
            .to_string()
    }

    fn post(&self, path: &str, body: &[u8], timeout: Duration) -> Reply {
        self.try_post(path, body, timeout)
            .unwrap_or_else(|error| panic!("{error}"))
    }

    pub fn try_post(&self, path: &str, body: &[u8], timeout: Duration) -> Result<Reply, String> {
        let head = format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n\
             Authorization: Bearer {}\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            self.bearer,
            body.len()
        );
        send(self.addr, &head, body, timeout)
            .map_err(|error| format!("POST {path} to {} failed: {error}", self.addr))
    }
}

/// Two joined members in one quorum domain, both `Ready`, with A as the sole
/// control-plane voter. `initial_replica_list` cannot choose RF 1 or RF 3 from
/// two eligible durable members, so a container create is refused by name as
/// `PlacementUnsatisfiable` without appending anything (`030` T032/T045).
pub fn boot_two_eligible(root: &Path, prefix: &str) -> (Cluster, [String; 2]) {
    let mut cluster = Cluster::create(root);
    let a_name = format!("{prefix}-a");
    let b_name = format!("{prefix}-b");
    let a = cluster.spawn(&NodePlan {
        name: a_name.clone(),
        az: "a".into(),
        bootstrap: true,
        seed: None,
        join_token: None,
        production_profile: false,
        transport: TransportLabOptions::default(),
        limit_lab: ProtocolLimitLabOptions::default(),
    });
    cluster.wait_ready(a);
    let admin_a = cluster.admin(a);
    let b = cluster.spawn(&NodePlan {
        name: b_name.clone(),
        az: "b".into(),
        bootstrap: false,
        seed: Some(a_name.clone()),
        join_token: Some(admin_a.mint_join_token(&b_name)),
        production_profile: false,
        transport: TransportLabOptions::default(),
        limit_lab: ProtocolLimitLabOptions::default(),
    });
    cluster.wait_ready(b);
    let members = roster_members(&admin_a.membership());
    let id = |name: &str| -> String {
        members
            .iter()
            .find(|(node_name, _, _)| node_name == name)
            .map(|(_, id, _)| id.clone())
            .unwrap_or_else(|| panic!("{name} missing from {members:?}"))
    };
    let id_a = id(&a_name);
    let id_b = id(&b_name);
    admin_a.admit_member(
        &id_b,
        &b_name,
        &cluster.internode_address(b),
        &cluster.replication_address(b),
        "lab",
    );
    (cluster, [id_a, id_b])
}

/// Members of the membership roster as `(node_name, node_id, status)`.
pub fn roster_members(roster: &Value) -> Vec<(String, String, String)> {
    roster["members"]
        .as_array()
        .unwrap_or(&Vec::new())
        .iter()
        .filter_map(|member| {
            Some((
                member.get("node_name")?.as_str()?.to_string(),
                member.get("node_id")?.as_str()?.to_string(),
                member.get("status")?.as_str()?.to_string(),
            ))
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn config_text(
    plan: &NodePlan,
    data_dir: &Path,
    admin_token: &Path,
    join_secret: &Path,
    master_key: &Path,
    join_token: &Path,
    ports: &[u16; 10],
    seed: Option<(&str, u16)>,
) -> String {
    fn fabric_transport(tls: &Option<(String, String)>) -> String {
        if let Some((cert, key)) = tls {
            format!(
                "  tls {{\n    certificate \"{cert}\";\n    key \"{key}\";\n  }}\n",
            )
        } else {
            "  plaintext;\n".into()
        }
    }
    let production_profile = if plan.production_profile {
        "  production_profile on;\n"
    } else {
        ""
    };
    let override_line = if plan.transport.allow_plaintext_internode_lab_override {
        "  allow_plaintext_internode_lab_override on;\n"
    } else {
        ""
    };
    let fabric = fabric_transport(&plan.transport.internode_tls);
    let tenant = fabric_transport(&plan.transport.tenant_tls);
    let prometheus_block = if plan.transport.with_prometheus {
        format!(
            "namespace demo {{ }}\n\
             protocols {{\n  prometheus {{\n    routing {{\n      default_container \"metrics\";\n    }}\n  }}\n}}\n\
             \n\
             entrypoint prometheus {{\n  address 127.0.0.1;\n  port {prom};\n  handler prometheus;\n{tenant}}}\n\
             \n",
            prom = ports[9],
            tenant = tenant,
        )
    } else {
        String::new()
    };
    let cluster = if plan.bootstrap {
        format!(
            "cluster {{\n  name demo;\n  bootstrap;\n  starter_namespace demo;\n  \
             topology_ladder az;\n  quorum_domain lab;\n  token_file {secret};\n{production_profile}{override_line}}}\n",
            secret = join_secret.display(),
        )
    } else {
        let (seed_name, seed_port) = seed.expect("a join plan names a running seed");
        let seed_addr = if plan.transport.internode_tls.is_some() {
            "tls://127.0.0.1"
        } else {
            "127.0.0.1"
        };
        let token_line = if plan.join_token.is_some() {
            format!("  join_token_file {};\n", join_token.display())
        } else {
            String::new()
        };
        format!(
            "cluster {{\n  name demo;\n  join;\n  starter_namespace demo;\n  \
             topology_ladder az;\n  quorum_domain lab;\n  token_file {secret};\n{token_line}{production_profile}{override_line}  \
             seeds {{\n    name {seed_name};\n    address {seed_addr};\n    port {seed_port};\n  }}\n}}\n",
            secret = join_secret.display(),
        )
    };
    format!(
        "node {{\n  name {name};\n  labels {{\n    az {az};\n  }}\n}}\n\
         \n\
         runtime {{\n  threads 2;\n  drain_timeout 5s;\n}}\n\
         \n\
         log {{\n  level info;\n  format text;\n}}\n\
         \n\
         admin {{\n  token_file {token};\n}}\n\
         \n\
         disable admin;\n\
         \n\
         {cluster}\
         \n\
         keys {{\n  master_key_file {master};\n  create_master_if_absent on;\n}}\n\
         \n\
         query_defaults {{\n  write_quorum TWO;\n  read_quorum ONE;\n}}\n\
         \n\
         {protocols_snippet}\
         entrypoint admin-http {{\n  address 127.0.0.1;\n  port {admin};\n  handler admin-http;\n  plaintext;\n}}\n\
         \n\
         {prometheus_block}\
         entrypoint internode {{\n  address 127.0.0.1;\n  port {internode};\n  handler internode;\n{fabric}}}\n\
         \n\
         entrypoint replication {{\n  address 127.0.0.1;\n  port {replication};\n  handler replication;\n{fabric}}}\n\
         \n\
         entrypoint redis {{\n  address 127.0.0.1;\n  port {redis};\n  handler redis;\n{tenant}}}\n\
         \n\
         entrypoint postgresql {{\n  address 127.0.0.1;\n  port {postgresql};\n  handler postgresql;\n{tenant}}}\n\
         \n\
         entrypoint cassandra {{\n  address 127.0.0.1;\n  port {cassandra};\n  handler cassandra;\n{tenant}}}\n\
         \n\
         entrypoint s3 {{\n  address 127.0.0.1;\n  port {s3};\n  handler s3;\n{tenant}}}\n\
         \n\
         entrypoint webdav {{\n  address 127.0.0.1;\n  port {webdav};\n  handler webdav;\n{tenant}}}\n\
         \n\
         entrypoint mongodb {{\n  address 127.0.0.1;\n  port {mongodb};\n  handler mongodb;\n{tenant}}}\n\
         \n\
         {extra_entrypoints}\
         storage {{\n  data_dir {data};\n  sync fdatasync;\n}}\n",
        name = plan.name,
        az = plan.az,
        token = admin_token.display(),
        master = master_key.display(),
        admin = ports[0],
        internode = ports[1],
        replication = ports[2],
        redis = ports[3],
        postgresql = ports[4],
        cassandra = ports[5],
        s3 = ports[6],
        webdav = ports[7],
        mongodb = ports[8],
        fabric = fabric,
        tenant = tenant,
        prometheus_block = prometheus_block,
        protocols_snippet = {
            let s = plan.limit_lab.protocols_snippet.trim();
            if s.is_empty() {
                String::new()
            } else {
                format!("{s}\n\n")
            }
        },
        extra_entrypoints = plan.limit_lab.extra_entrypoints.clone(),
        data = data_dir.display(),
    )
}

/// Generate a self-signed PEM cert/key pair for fabric TLS tests (`031` SC-010).
pub fn gen_self_signed_tls(dir: &Path) -> (String, String) {
    use std::process::Command;
    let cert = dir.join("fabric-cert.pem");
    let key = dir.join("fabric-key.pem");
    let csr = dir.join("fabric.csr");
    let req = Command::new("openssl")
        .args([
            "req",
            "-newkey",
            "rsa:2048",
            "-keyout",
            key.to_str().unwrap(),
            "-out",
            csr.to_str().unwrap(),
            "-nodes",
            "-subj",
            "/CN=localhost",
            "-addext",
            "subjectAltName=DNS:localhost,IP:127.0.0.1",
        ])
        .status()
        .expect("openssl req");
    assert!(req.success(), "openssl req failed");
    let ext = dir.join("fabric-ext.cnf");
    std::fs::write(
        &ext,
        "subjectAltName=DNS:localhost,IP:127.0.0.1\n",
    )
    .expect("write san ext");
    let sign = Command::new("openssl")
        .args([
            "x509",
            "-req",
            "-days",
            "30",
            "-in",
            csr.to_str().unwrap(),
            "-signkey",
            key.to_str().unwrap(),
            "-out",
            cert.to_str().unwrap(),
            "-extfile",
            ext.to_str().unwrap(),
        ])
        .status()
        .expect("openssl x509");
    assert!(sign.success(), "openssl x509 failed");
    (
        cert.to_str().unwrap().to_string(),
        key.to_str().unwrap().to_string(),
    )
}

/// Drop heartbeat spam so a failure still shows the lines that explain it.
fn tail_log(text: &str) -> String {
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.contains("failed to send a heartbeat"))
        .collect();
    let start = lines.len().saturating_sub(40);
    lines[start..].join("\n")
}

/// POSIX fifo gate for `030` P9-14 commit failpoints (`crates/commit/src/failpoint.rs`).
pub struct CommitFailpointGate {
    fifo_path: PathBuf,
    hit_path: PathBuf,
}

impl CommitFailpointGate {
    pub fn new(root: &Path) -> Self {
        let fifo_path = root.join("commit-failpoint.fifo");
        let hit_path = PathBuf::from(format!("{}.hit", fifo_path.display()));
        if fifo_path.exists() {
            fs::remove_file(&fifo_path).expect("remove stale fifo");
        }
        if hit_path.exists() {
            fs::remove_file(&hit_path).expect("remove stale hit marker");
        }
        let status = Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .expect("mkfifo for commit failpoint");
        assert!(status.success(), "mkfifo {}", fifo_path.display());
        Self {
            fifo_path,
            hit_path,
        }
    }

    pub fn fifo_path(&self) -> &Path {
        &self.fifo_path
    }

    pub fn hit_path(&self) -> &Path {
        &self.hit_path
    }

    pub fn arm_node(&self, cluster: &mut Cluster, node: usize, site: &str) {
        cluster.set_daemon_env(
            node,
            "SPACESTORAGE_COMMIT_FAILPOINT",
            site,
        );
        cluster.set_daemon_env(
            node,
            "SPACESTORAGE_COMMIT_FAILPOINT_FIFO",
            &self.fifo_path.to_string_lossy(),
        );
    }

    /// Blocks until the daemon reaches the armed seam and opens the fifo for read.
    pub fn wait_until_seam(&self) -> File {
        OpenOptions::new()
            .write(true)
            .open(&self.fifo_path)
            .unwrap_or_else(|error| panic!("open fifo {} for seam: {error}", self.fifo_path.display()))
    }

    pub fn after_durable_commit_before_reply() -> &'static str {
        commit_failpoint_site::AFTER_DURABLE_COMMIT_BEFORE_CLIENT_REPLY
    }

    pub fn before_durable_commit() -> &'static str {
        commit_failpoint_site::BEFORE_DURABLE_COMMIT
    }
}

pub fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind an ephemeral port")
        .local_addr()
        .unwrap()
        .port()
}

#[cfg(test)]
mod harness_profile_tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn production_profile_emitted_independently_of_commit_path() {
        let root = tempfile::tempdir().expect("temp");
        let plan_lab = NodePlan {
            name: "lab".into(),
            az: "a".into(),
            bootstrap: true,
            seed: None,
            join_token: None,
            production_profile: false,
            transport: TransportLabOptions::default(),
            limit_lab: ProtocolLimitLabOptions::default(),
        };
        let plan_prod = NodePlan {
            production_profile: true,
            transport: TransportLabOptions::default(),
            ..plan_lab.clone()
        };
        let ports = [1u16; 10];
        let lab = config_text(
            &plan_lab,
            Path::new("/data"),
            Path::new("/admin.token"),
            Path::new("/join.secret"),
            Path::new("/master.key"),
            Path::new("/join.token"),
            &ports,
            None,
        );
        let prod = config_text(
            &plan_prod,
            Path::new("/data"),
            Path::new("/admin.token"),
            Path::new("/join.secret"),
            Path::new("/master.key"),
            Path::new("/join.token"),
            &ports,
            None,
        );
        assert!(!lab.contains("production_profile on"));
        assert!(prod.contains("production_profile on"));
        let _ = root;
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).expect("create restore data dir");
    for entry in fs::read_dir(src).expect("read snapshot") {
        let entry = entry.expect("snapshot entry");
        let to = dst.join(entry.file_name());
        if entry.file_type().expect("file type").is_dir() {
            copy_dir_recursive(&entry.path(), &to);
        } else {
            fs::copy(entry.path(), to).expect("copy snapshot file");
        }
    }
}

fn get(addr: SocketAddr, path: &str) -> std::io::Result<Reply> {
    let head = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
    send(addr, &head, b"", Duration::from_secs(5))
}

fn send(addr: SocketAddr, head: &str, body: &[u8], timeout: Duration) -> std::io::Result<Reply> {
    let mut stream = TcpStream::connect_timeout(&addr, timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()?;
    read_reply(&mut stream)
}

fn read_reply(stream: &mut TcpStream) -> std::io::Result<Reply> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        if let Some(reply) = parse_reply(&raw, false) {
            return Ok(reply);
        }
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                break;
            }
            Err(error) => return Err(error),
        }
    }
    parse_reply(&raw, true).ok_or_else(|| {
        std::io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "no complete HTTP reply in {:?}",
                String::from_utf8_lossy(&raw)
            ),
        )
    })
}

fn parse_reply(raw: &[u8], eof: bool) -> Option<Reply> {
    let split = raw.windows(4).position(|window| window == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut lines = head.split("\r\n");
    let status: u16 = lines.next()?.split_whitespace().nth(1)?.parse().ok()?;
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| {
            line.split_once(':')
                .map(|(key, value)| (key.trim().to_string(), value.trim().to_string()))
        })
        .collect();
    let rest = &raw[split + 4..];
    let declared = headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.parse::<usize>().ok());
    let body = match declared {
        Some(length) if rest.len() < length => {
            if !eof {
                return None;
            }
            rest.to_vec()
        }
        Some(length) => rest[..length].to_vec(),
        None if !eof => return None,
        None => rest.to_vec(),
    };
    Some(Reply {
        status,
        headers,
        body,
    })
}
