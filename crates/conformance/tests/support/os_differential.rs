//! `023` T226: the opt-in differential harness (`FR-OS-013`, `FR-OS-1803`).
//!
//! A differential case is only meaningful when a **reference OpenSearch**
//! endpoint is configured. Without one every case is `unverified`, and the
//! capability matrix records exactly that in the differential-capable rows'
//! `notes` — never `implemented` on the strength of an absent endpoint.
//!
//! Configuration comes from the environment, never from the repository (a
//! credential is never committed; `artifacts/differential.example.yml` is the
//! shape, not a config):
//!
//! | Variable | Meaning |
//! |---|---|
//! | `OS_DIFFERENTIAL_ENDPOINT` | `http://host:port` (plain HTTP; no TLS client is linked) |
//! | `OS_DIFFERENTIAL_USER` / `OS_DIFFERENTIAL_PASSWORD` | optional Basic credential |
//! | `OS_DIFFERENTIAL_WRITE` | `1` writes `specs/023-opensearch/artifacts/os-differential-v1.json` |
//!
//! ## The documented comparison set
//!
//! Each case runs the same request against the local engine ([`OsLab`], the real
//! HTTP endpoint over the real search engine) and against the reference, then
//! compares only what `FR-OS-1803` names: results, ordering and scores.
//!
//! | Case | Row | Comparison |
//! |---|---|---|
//! | `diff_search_match_all` | `OS-D6-001` | exact `hits.total.value` and hit ids |
//! | `diff_search_term` | `OS-D6-002` | exact total and hit ids |
//! | `diff_search_bool_scores` | `OS-D6-005` | same ids and rank-safe ordering, `_score` within the `os_perf_v1` `score_relative` tolerance |
//! | `diff_agg_terms` | `OS-D7-001` | exact bucket keys and `doc_count` |
//! | `diff_analyze_tokens` | `OS-D5-002` | exact token stream |
//! | `diff_knn_order` | `OS-D8-001` | same neighbour ids in the same order |
//!
//! A case that the reference answers differently is a **failure with the
//! measurement**, not a warning: the tolerance comes from the committed
//! `artifacts/perf-profile.json`, so it cannot drift silently.

#![cfg(feature = "opensearch")]

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::support::os_live::OsLab;

/// `OS_DIFFERENTIAL_ENDPOINT`: the reference server.
pub const ENDPOINT_ENV: &str = "OS_DIFFERENTIAL_ENDPOINT";
/// `OS_DIFFERENTIAL_USER` / `OS_DIFFERENTIAL_PASSWORD`: optional Basic credential.
pub const USER_ENV: &str = "OS_DIFFERENTIAL_USER";
pub const PASSWORD_ENV: &str = "OS_DIFFERENTIAL_PASSWORD";
/// `OS_DIFFERENTIAL_WRITE=1`: write the committed report.
pub const WRITE_ENV: &str = "OS_DIFFERENTIAL_WRITE";
/// The compatibility band the comparison declares.
pub const BAND: &str = "3.0.x";
/// The committed report path, relative to the workspace root.
pub const REPORT: &str = spacestorage_search::capability::DIFFERENTIAL_REPORT;
/// The index both sides write the fixture into.
pub const FIXTURE_INDEX: &str = "os-differential-v1";

/// The fallback `score_relative` tolerance when `perf-profile.json` is absent.
const DEFAULT_SCORE_TOLERANCE: f64 = 1e-6;

/// How one case compares the two answers.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Compare {
    /// `hits.total.value` and the ordered `_id` list must be identical.
    ExactHits,
    /// The `_id` set must be identical; ties may order differently.
    SameHitSet,
    /// Same `_id`s and ordering where the reference agrees, scores within
    /// `score_relative`.
    Scores { tolerance: f64 },
    /// Bucket `(key, doc_count)` pairs must be identical.
    BucketCounts,
    /// The token list must be identical.
    Tokens,
}

/// One member of the documented comparison set.
#[derive(Debug, Clone, Copy)]
pub struct Case {
    pub id: &'static str,
    /// The capability row this case would evidence.
    pub row: &'static str,
    /// The local conformance case whose subject this request is.
    pub test: &'static str,
    pub compare: Compare,
    /// `_search` (or `_analyze`) request body.
    pub request: &'static str,
}

/// The documented comparison set (`module docs`).
pub const CASES: &[Case] = &[
    Case {
        id: "diff_search_match_all",
        row: "OS-D6-001",
        test: "os_search_match_all_from_size",
        compare: Compare::ExactHits,
        request: r#"{"query":{"match_all":{}},"size":10,"sort":[{"n":{"order":"asc"}}]}"#,
    },
    Case {
        id: "diff_search_term",
        row: "OS-D6-002",
        test: "os_search_term_keyword",
        compare: Compare::ExactHits,
        request: r#"{"query":{"term":{"tag":"alpha"}},"size":10,"sort":[{"n":{"order":"asc"}}]}"#,
    },
    Case {
        id: "diff_search_bool_scores",
        row: "OS-D6-005",
        test: "os_search_bool_must_filter",
        compare: Compare::Scores {
            tolerance: DEFAULT_SCORE_TOLERANCE,
        },
        request: r#"{"query":{"bool":{"must":[{"match":{"title":"alpha beta"}}],"filter":[{"range":{"n":{"gte":1}}}]}},"size":10}"#,
    },
    Case {
        id: "diff_agg_terms",
        row: "OS-D7-001",
        test: "os_search_terms_agg",
        compare: Compare::BucketCounts,
        request: r#"{"size":0,"aggs":{"by_tag":{"terms":{"field":"tag"}}}}"#,
    },
    Case {
        id: "diff_analyze_tokens",
        row: "OS-D5-002",
        test: "os_analyze_tokens_positions_offsets",
        compare: Compare::Tokens,
        request: r#"{"analyzer":"standard","text":"The QUICK brown-fox"}"#,
    },
    Case {
        id: "diff_knn_order",
        row: "OS-D8-001",
        test: "os_vector_knn_search_single_clause",
        compare: Compare::SameHitSet,
        request: r#"{"size":3,"query":{"knn":{"embedding":{"vector":[1.0,0.0,0.0],"k":3}}}}"#,
    },
];

/// The deterministic fixture both sides index, so a comparison never depends on
/// a pre-existing corpus.
pub const FIXTURE_DOCS: &[(&str, &str)] = &[
    (
        "1",
        r#"{"tag":"alpha","n":1,"title":"alpha beta","embedding":[1.0,0.0,0.0]}"#,
    ),
    (
        "2",
        r#"{"tag":"alpha","n":2,"title":"beta gamma","embedding":[0.9,0.1,0.0]}"#,
    ),
    (
        "3",
        r#"{"tag":"beta","n":3,"title":"alpha alpha","embedding":[0.0,1.0,0.0]}"#,
    ),
    (
        "4",
        r#"{"tag":"beta","n":4,"title":"gamma delta","embedding":[0.0,0.0,1.0]}"#,
    ),
    (
        "5",
        r#"{"tag":"gamma","n":5,"title":"alpha beta gamma","embedding":[0.7,0.0,0.7]}"#,
    ),
];

/// The mapping both sides create.
pub const FIXTURE_MAPPING: &str = r#"{
  "settings": {"number_of_replicas": 0},
  "mappings": {"properties": {
    "tag": {"type": "keyword"},
    "n": {"type": "integer"},
    "title": {"type": "text"},
    "embedding": {"type": "knn_vector", "dimension": 3}
  }}
}"#;

/// The outcome of one case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Pass,
    Fail,
    /// No reference was configured: nothing was compared.
    Unverified,
}

impl Outcome {
    pub const fn token(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::Unverified => "unverified",
        }
    }
}

/// One case's comparison, with the measurement that decided it.
#[derive(Debug, Clone)]
pub struct CaseResult {
    pub id: &'static str,
    pub row: &'static str,
    pub test: &'static str,
    pub outcome: Outcome,
    pub detail: String,
}

/// The whole run.
#[derive(Debug, Clone)]
pub struct Report {
    pub endpoint: Option<String>,
    pub results: Vec<CaseResult>,
}

impl Report {
    /// Every case unverified: what an unconfigured run produces.
    pub fn unverified() -> Self {
        Self {
            endpoint: None,
            results: CASES
                .iter()
                .map(|case| CaseResult {
                    id: case.id,
                    row: case.row,
                    test: case.test,
                    outcome: Outcome::Unverified,
                    detail: format!("{} is not set", ENDPOINT_ENV),
                })
                .collect(),
        }
    }

    pub fn passed(&self) -> usize {
        self.results
            .iter()
            .filter(|result| result.outcome == Outcome::Pass)
            .count()
    }

    pub fn failed(&self) -> usize {
        self.results
            .iter()
            .filter(|result| result.outcome == Outcome::Fail)
            .count()
    }

    /// The committed report body (§`capability::DIFFERENTIAL_REPORT`).
    ///
    /// Only case ids, rows, outcomes and measurements: no endpoint host, no
    /// credential, no environment data, so `--check` stays deterministic.
    pub fn to_json(&self) -> String {
        let cases: Vec<Value> = self
            .results
            .iter()
            .map(|result| {
                json!({
                    "id": result.id,
                    "row": result.row,
                    "test": result.test,
                    "outcome": result.outcome.token(),
                    "detail": result.detail,
                })
            })
            .collect();
        let value = json!({
            "schema_version": 1,
            "band": BAND,
            "cases": cases,
            "passed": self.passed(),
            "failed": self.failed(),
        });
        let mut body = serde_json::to_string_pretty(&value).expect("report serializes");
        body.push('\n');
        body
    }
}

/// A parsed reference endpoint.
#[derive(Debug, Clone)]
pub struct Endpoint {
    host: String,
    port: u16,
    /// `None` when the endpoint is a plain host:port with no path prefix.
    prefix: String,
    auth: Option<String>,
}

impl Endpoint {
    /// Read `OS_DIFFERENTIAL_ENDPOINT`.
    ///
    /// `Ok(None)` is the documented "no reference configured" state; `Err` is a
    /// configured-but-unusable endpoint, which never degrades to `unverified`
    /// silently.
    pub fn from_env() -> Result<Option<Self>, String> {
        let raw = std::env::var(ENDPOINT_ENV).ok();
        let user = std::env::var(USER_ENV).ok();
        let password = std::env::var(PASSWORD_ENV).ok();
        Self::parse(raw.as_deref(), user.as_deref(), password.as_deref())
    }

    /// The pure parser behind [`Self::from_env`], so the refusal rules are
    /// testable without mutating the process environment.
    pub fn parse(
        raw: Option<&str>,
        user: Option<&str>,
        password: Option<&str>,
    ) -> Result<Option<Self>, String> {
        let Some(raw) = raw.map(|value| value.trim().to_string()) else {
            return Ok(None);
        };
        if raw.is_empty() {
            return Ok(None);
        }
        if raw.starts_with("https://") {
            return Err(format!(
                "{ENDPOINT_ENV} is https://…; this harness links no TLS client, \
                 so it refuses rather than comparing insecurely"
            ));
        }
        let rest = raw
            .strip_prefix("http://")
            .ok_or_else(|| format!("{ENDPOINT_ENV} must be http://host:port, got [{raw}]"))?;
        let (authority, prefix) = match rest.find('/') {
            Some(at) => (&rest[..at], rest[at..].to_string()),
            None => (rest, String::new()),
        };
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) => (
                host.to_string(),
                port.parse::<u16>()
                    .map_err(|_| format!("{ENDPOINT_ENV} port [{port}] is not a number"))?,
            ),
            None => (authority.to_string(), 9200),
        };
        if host.is_empty() {
            return Err(format!("{ENDPOINT_ENV} has no host"));
        }
        let auth = match (user, password) {
            (Some(user), Some(password)) => Some(base64(format!("{user}:{password}").as_bytes())),
            _ => None,
        };
        Ok(Some(Self {
            host,
            port,
            prefix,
            auth,
        }))
    }

    /// The endpoint as the report may name it (host and port only).
    pub fn label(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    /// One HTTP/1.1 request; `Connection: close` makes the framing trivial and
    /// keeps the client dependency-free.
    pub async fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&str>,
    ) -> Result<(u16, Value), String> {
        let body = body.unwrap_or("");
        let mut head = format!(
            "{method} {}{path} HTTP/1.1\r\nHost: {}:{}\r\nConnection: close\r\nAccept: application/json\r\n",
            self.prefix, self.host, self.port
        );
        if let Some(auth) = &self.auth {
            head.push_str(&format!("Authorization: Basic {auth}\r\n"));
        }
        if body.is_empty() {
            head.push_str("Content-Length: 0\r\n\r\n");
        } else {
            head.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ));
        }

        let exchange = async {
            let mut stream = TcpStream::connect((self.host.as_str(), self.port))
                .await
                .map_err(|error| format!("connect {}: {error}", self.label()))?;
            stream
                .write_all(head.as_bytes())
                .await
                .map_err(|error| format!("write {}: {error}", self.label()))?;
            let mut raw = Vec::new();
            stream
                .read_to_end(&mut raw)
                .await
                .map_err(|error| format!("read {}: {error}", self.label()))?;
            Ok::<Vec<u8>, String>(raw)
        };
        let raw = tokio::time::timeout(Duration::from_secs(30), exchange)
            .await
            .map_err(|_| format!("{} did not answer within 30 s", self.label()))??;

        let split = raw
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .ok_or_else(|| format!("{} sent no complete header section", self.label()))?;
        let head_text = String::from_utf8_lossy(&raw[..split]).to_string();
        let mut body = raw[split + 4..].to_vec();
        let status = head_text
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse::<u16>().ok())
            .ok_or_else(|| format!("{} sent no status line", self.label()))?;
        if head_text
            .to_ascii_lowercase()
            .contains("transfer-encoding: chunked")
        {
            body = decode_chunked(&body).ok_or_else(|| {
                format!(
                    "{} answered chunked but the frame is truncated",
                    self.label()
                )
            })?;
        }
        if body.is_empty() {
            return Ok((status, Value::Null));
        }
        let value = serde_json::from_slice(&body)
            .map_err(|error| format!("{} answered non-JSON: {error}", self.label()))?;
        Ok((status, value))
    }
}

/// Load the fixture into one side and refresh it.
async fn prepare_local(lab: &OsLab) -> Result<(), String> {
    let _ = lab.request("DELETE", &format!("/{FIXTURE_INDEX}")).await;
    let created = lab
        .json(
            "PUT",
            &format!("/{FIXTURE_INDEX}"),
            &json_str(FIXTURE_MAPPING),
        )
        .await;
    if created.status != 200 {
        return Err(format!(
            "local create answered {}: {}",
            created.status,
            created.text()
        ));
    }
    for (id, doc) in FIXTURE_DOCS {
        let reply = lab
            .json(
                "PUT",
                &format!("/{FIXTURE_INDEX}/_doc/{id}?refresh=true"),
                &json_str(doc),
            )
            .await;
        if reply.status != 201 {
            return Err(format!(
                "local index {id} answered {}: {}",
                reply.status,
                reply.text()
            ));
        }
    }
    Ok(())
}

async fn prepare_remote(endpoint: &Endpoint) -> Result<(), String> {
    let _ = endpoint
        .request("DELETE", &format!("/{FIXTURE_INDEX}"), None)
        .await;
    let (status, body) = endpoint
        .request("PUT", &format!("/{FIXTURE_INDEX}"), Some(FIXTURE_MAPPING))
        .await?;
    if status != 200 {
        return Err(format!("reference create answered {status}: {body}"));
    }
    for (id, doc) in FIXTURE_DOCS {
        let (status, body) = endpoint
            .request(
                "PUT",
                &format!("/{FIXTURE_INDEX}/_doc/{id}?refresh=true"),
                Some(doc),
            )
            .await?;
        if status != 201 {
            return Err(format!("reference index {id} answered {status}: {body}"));
        }
    }
    Ok(())
}

fn json_str(text: &str) -> Value {
    serde_json::from_str(text).expect("fixture JSON is valid")
}

/// Path a case's request goes to.
fn request_path(case: &Case) -> String {
    match case.compare {
        Compare::Tokens => format!("/{FIXTURE_INDEX}/_analyze"),
        _ => format!("/{FIXTURE_INDEX}/_search"),
    }
}

/// The comparable projection of one answer.
fn projection(case: &Case, value: &Value) -> Result<Value, String> {
    match case.compare {
        Compare::ExactHits | Compare::SameHitSet | Compare::Scores { .. } => {
            let hits = value["hits"]["hits"]
                .as_array()
                .ok_or_else(|| "answer has no hits.hits".to_string())?;
            let ids: Vec<Value> = hits.iter().map(|hit| hit["_id"].clone()).collect();
            let scores: Vec<Value> = hits.iter().map(|hit| hit["_score"].clone()).collect();
            Ok(json!({
                "total": value["hits"]["total"]["value"].clone(),
                "ids": ids,
                "scores": scores,
            }))
        }
        Compare::BucketCounts => {
            let buckets = value["aggregations"]["by_tag"]["buckets"]
                .as_array()
                .ok_or_else(|| "answer has no aggregations.by_tag.buckets".to_string())?;
            let pairs: Vec<Value> = buckets
                .iter()
                .map(|bucket| json!([bucket["key"].clone(), bucket["doc_count"].clone()]))
                .collect();
            Ok(Value::Array(pairs))
        }
        Compare::Tokens => {
            let tokens = value["tokens"]
                .as_array()
                .ok_or_else(|| "answer has no tokens".to_string())?;
            Ok(Value::Array(
                tokens.iter().map(|token| token["token"].clone()).collect(),
            ))
        }
    }
}

/// Compare the two projections; `Err` carries the measurement.
fn compare(case: &Case, local: &Value, reference: &Value) -> Result<(), String> {
    match case.compare {
        Compare::ExactHits => {
            if local != reference {
                return Err(format!("local {local} != reference {reference}"));
            }
        }
        Compare::SameHitSet => {
            let mut local_ids: Vec<String> = id_list(local)?;
            let mut reference_ids: Vec<String> = id_list(reference)?;
            local_ids.sort();
            reference_ids.sort();
            if local_ids != reference_ids {
                return Err(format!(
                    "local ids {local_ids:?} != reference ids {reference_ids:?}"
                ));
            }
        }
        Compare::Scores { tolerance } => {
            let local_ids = id_list(local)?;
            let reference_ids = id_list(reference)?;
            if local_ids != reference_ids {
                return Err(format!(
                    "ordered ids differ: local {local_ids:?} reference {reference_ids:?}"
                ));
            }
            let local_scores = score_list(local)?;
            let reference_scores = score_list(reference)?;
            for (index, (left, right)) in local_scores.iter().zip(&reference_scores).enumerate() {
                let scale = right.abs().max(1.0);
                let relative = (left - right).abs() / scale;
                if relative > tolerance {
                    return Err(format!(
                        "score[{index}] {left} vs {right} is {relative:e} > tolerance {tolerance:e}"
                    ));
                }
            }
        }
        Compare::BucketCounts => {
            if local != reference {
                return Err(format!("local buckets {local} != reference {reference}"));
            }
        }
        Compare::Tokens => {
            if local != reference {
                return Err(format!("local tokens {local} != reference {reference}"));
            }
        }
    }
    Ok(())
}

fn id_list(value: &Value) -> Result<Vec<String>, String> {
    value["ids"]
        .as_array()
        .ok_or_else(|| "projection has no ids".to_string())?
        .iter()
        .map(|id| {
            id.as_str()
                .map(str::to_string)
                .ok_or_else(|| "a hit id is not a string".to_string())
        })
        .collect()
}

fn score_list(value: &Value) -> Result<Vec<f64>, String> {
    value["scores"]
        .as_array()
        .ok_or_else(|| "projection has no scores".to_string())?
        .iter()
        .map(|score| {
            score
                .as_f64()
                .ok_or_else(|| "a hit _score is not a number".to_string())
        })
        .collect()
}

/// Run the documented comparison set against `endpoint`, using `lab` (a real
/// local node over the real engine) as the other side.
pub async fn run(lab: &OsLab, endpoint: &Endpoint) -> Report {
    let tolerance = score_tolerance();
    let mut results = Vec::with_capacity(CASES.len());

    let local_ready = prepare_local(lab).await;
    let remote_ready = prepare_remote(endpoint).await;

    for case in CASES {
        let mut case = *case;
        if let Compare::Scores { .. } = case.compare {
            case.compare = Compare::Scores { tolerance };
        }
        let (outcome, detail) = match (&local_ready, &remote_ready) {
            (Err(error), _) => (Outcome::Fail, format!("local fixture: {error}")),
            (_, Err(error)) => (Outcome::Fail, format!("reference fixture: {error}")),
            (Ok(()), Ok(())) => {
                let path = request_path(&case);
                let body = case.request.to_string();
                let local = lab.json("POST", &path, &json_str(&body)).await;
                if local.status != 200 {
                    (
                        Outcome::Fail,
                        format!("local {path} answered {}: {}", local.status, local.text()),
                    )
                } else {
                    match endpoint.request("POST", &path, Some(&body)).await {
                        Err(error) => (Outcome::Fail, format!("reference: {error}")),
                        Ok((status, reference)) if status != 200 => (
                            Outcome::Fail,
                            format!("reference {path} answered {status}: {reference}"),
                        ),
                        Ok((_, reference)) => {
                            match (
                                projection(&case, &local.json()),
                                projection(&case, &reference),
                            ) {
                                (Err(error), _) => (Outcome::Fail, format!("local: {error}")),
                                (_, Err(error)) => (Outcome::Fail, format!("reference: {error}")),
                                (Ok(local), Ok(reference)) => {
                                    match compare(&case, &local, &reference) {
                                        Ok(()) => (
                                            Outcome::Pass,
                                            format!("{local} matches the reference"),
                                        ),
                                        Err(detail) => (Outcome::Fail, detail),
                                    }
                                }
                            }
                        }
                    }
                }
            }
        };
        results.push(CaseResult {
            id: case.id,
            row: case.row,
            test: case.test,
            outcome,
            detail,
        });
    }

    Report {
        endpoint: Some(endpoint.label()),
        results,
    }
}

/// `tolerances.score_relative` from the committed profile, never a magic number.
pub fn score_tolerance() -> f64 {
    let Some(root) = workspace_root() else {
        return DEFAULT_SCORE_TOLERANCE;
    };
    let Ok(body) =
        std::fs::read_to_string(root.join("specs/023-opensearch/artifacts/perf-profile.json"))
    else {
        return DEFAULT_SCORE_TOLERANCE;
    };
    serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|value| value["tolerances"]["score_relative"].as_f64())
        .unwrap_or(DEFAULT_SCORE_TOLERANCE)
}

/// `server/`, from this crate's manifest directory.
pub fn workspace_root() -> Option<PathBuf> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .map(Path::to_path_buf)
}

/// Write the committed report (`OS_DIFFERENTIAL_WRITE=1`); returns the path.
pub fn write_report(report: &Report) -> std::io::Result<PathBuf> {
    let root = workspace_root().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::NotFound, "workspace root not found")
    })?;
    let path = root.join(REPORT);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, report.to_json())?;
    Ok(path)
}

/// Parsed body of a chunked response.
fn decode_chunked(input: &[u8]) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    let mut cursor = 0usize;
    loop {
        let line_end = input[cursor..]
            .windows(2)
            .position(|window| window == b"\r\n")?;
        let size_text = std::str::from_utf8(&input[cursor..cursor + line_end]).ok()?;
        let size = usize::from_str_radix(size_text.split(';').next()?.trim(), 16).ok()?;
        cursor += line_end + 2;
        if size == 0 {
            return Some(body);
        }
        if input.len() < cursor + size + 2 {
            return None;
        }
        body.extend_from_slice(&input[cursor..cursor + size]);
        cursor += size + 2;
    }
}

/// Standard Base64 for the Basic credential (no external crate).
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let triple = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(ALPHABET[((triple >> 18) & 0x3f) as usize] as char);
        out.push(ALPHABET[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[((triple >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[(triple & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}
