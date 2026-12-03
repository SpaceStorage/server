//! `os_perf_corpus` — install the deterministic `os_perf_v1` fixture.
//!
//! ```text
//! cargo run -p spacestorage-search --bin os_perf_corpus -- --profile small
//! cargo run -p spacestorage-search --bin os_perf_corpus -- --profile standard --dir /data/os_perf
//! ```
//!
//! A custom size keeps the committed profile name and seed:
//!
//! ```text
//! cargo run -p spacestorage-search --bin os_perf_corpus -- --docs 20000 --segments 4
//! ```
//!
//! The report printed on stdout is real: shard, segment, document and byte
//! counts come from the committed manifests, never from the requested shape.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, RwLock};

use serde_json::json;

use spacestorage_search::index::IndexEngine;
use spacestorage_search::perf_corpus::{OsPerfCorpus, OsPerfProfile};
use spacestorage_search::{SearchOptions, SyncMode};
use spacestorage_types::ContainerCatalog;

const USAGE: &str = "usage: os_perf_corpus \
[--profile small|standard] [--docs N] [--indices N] [--shards N] [--segments N] \
[--dir PATH]";

fn main() -> ExitCode {
    match run(std::env::args().skip(1)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::from(2)
        }
    }
}

#[tokio::main]
async fn run(args: impl Iterator<Item = String>) -> Result<(), String> {
    let mut profile = OsPerfProfile::small();
    let mut dir = None::<PathBuf>;
    let args: Vec<String> = args.collect();
    let mut position = 0;
    while position < args.len() {
        let flag = args[position].clone();
        let take = |position: &mut usize| -> Result<String, String> {
            *position += 1;
            args.get(*position)
                .cloned()
                .ok_or_else(|| format!("{USAGE}\nmissing value for [{flag}]"))
        };
        match flag.as_str() {
            "--profile" => match take(&mut position)?.as_str() {
                "small" => profile = OsPerfProfile::small(),
                "standard" => profile = OsPerfProfile::standard(),
                other => return Err(format!("unknown profile [{other}]\n{USAGE}")),
            },
            "--docs" => {
                profile.docs_per_index = parse(&take(&mut position)?, "--docs")?;
            }
            "--indices" => {
                profile.indices = parse(&take(&mut position)?, "--indices")?;
            }
            "--shards" => {
                profile.shards = parse(&take(&mut position)?, "--shards")?;
            }
            "--segments" => {
                profile.segments_per_shard = parse(&take(&mut position)?, "--segments")?;
            }
            "--dir" => dir = Some(PathBuf::from(take(&mut position)?)),
            other => return Err(format!("unknown argument [{other}]\n{USAGE}")),
        }
        position += 1;
    }
    if profile.docs_per_index == 0 || profile.shards == 0 || profile.segments_per_shard == 0 {
        return Err(format!("docs, shards and segments must be positive\n{USAGE}"));
    }
    let dir = match dir {
        Some(dir) => dir,
        None => std::env::temp_dir().join(format!("os_perf_corpus_{}", std::process::id())),
    };
    std::fs::create_dir_all(&dir).map_err(|error| format!("cannot create {}: {error}", dir.display()))?;

    let engine = IndexEngine::open(
        SearchOptions::rooted_at(&dir),
        Arc::new(RwLock::new(ContainerCatalog::complete_product())),
        "perf",
        "os-perf-corpus",
        SyncMode::Fdatasync,
    )
    .await
    .map_err(|error| error.to_string())?;
    let corpus = OsPerfCorpus::new(profile);
    let report = corpus
        .install(&engine)
        .await
        .map_err(|error| error.to_string())?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "profile": report.profile,
            "seed": format!("0x{:x}", profile.seed),
            "requested": {
                "indices": profile.indices,
                "docs_per_index": profile.docs_per_index,
                "shards": profile.shards,
                "segments_per_shard": profile.segments_per_shard,
            },
            "installed": {
                "indices": report.indices,
                "shards": report.shards,
                "documents": report.documents,
                "segments": report.segments,
                "bytes": report.bytes,
            },
            "root": dir.display().to_string(),
        }))
        .expect("report serializes")
    );
    Ok(())
}

fn parse<T: std::str::FromStr>(text: &str, flag: &str) -> Result<T, String> {
    text.parse()
        .map_err(|_| format!("[{flag}] expects a number, got [{text}]"))
}
