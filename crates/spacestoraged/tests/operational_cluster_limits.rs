//! `031` resource limits, pub/sub, and pagination process tests.
#![cfg(unix)]

#[path = "support/mod.rs"]
mod support;

use bson::{Bson, doc};
use support::cassandra::CqlClient;
use support::cluster::{
    Cluster, NodePlan, ProtocolLimitLabOptions, TransportLabOptions, free_port,
    lab_transport_for_production_profile,
};
use support::mongodb;
use support::redis::{command, RespReply};
use support::s3;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn kill_stray_daemons_for_cluster_root(root: &std::path::Path) {
    let marker = root.display().to_string();
    let _ = std::process::Command::new("pkill")
        .args(["-9", "-f", &format!("spacestoraged --config {marker}")])
        .status();
    std::thread::sleep(Duration::from_millis(400));
}

/// Read a refusal even if the peer resets after the native error is written.
fn read_refusal_bytes(stream: &mut TcpStream) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::BrokenPipe
                ) =>
            {
                break;
            }
            Err(err) => panic!("refusal read: {err}"),
        }
    }
    out
}

fn boot_one(protocols_snippet: &str) -> (tempfile::TempDir, Cluster) {
    let root = tempfile::tempdir().expect("tempdir");
    kill_stray_daemons_for_cluster_root(root.path());
    let mut cluster = Cluster::create(root.path());
    let idx = cluster.spawn(&NodePlan {
        name: "limit-node".into(),
        az: "a".into(),
        bootstrap: true,
        seed: None,
        join_token: None,
        production_profile: false,
        transport: TransportLabOptions::default(),
        limit_lab: ProtocolLimitLabOptions {
            protocols_snippet: protocols_snippet.to_string(),
            ..ProtocolLimitLabOptions::default()
        },
    });
    cluster.wait_ready(idx);
    (root, cluster)
}

/// Resident set size in KiB for a child `spacestoraged` process (`ps` on Unix).
fn assert_rss_not_proportional(pid: u32, before: u64, declared_bytes: u64, label: &str) {
    let after = process_rss_kib(pid).expect("rss sample after oversize");
    let delta_kib = after.saturating_sub(before);
    let proportional_kib = declared_bytes / 1024;
    let ceiling_kib = (proportional_kib / 10).max(8 * 1024);
    assert!(
        delta_kib < ceiling_kib,
        "{label}: RSS grew by {delta_kib} KiB (before {before}, after {after}); \
         expected well below ~10% of declared {declared_bytes} bytes ({proportional_kib} KiB)"
    );
}

fn process_rss_kib(pid: u32) -> Option<u64> {
    let output = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u64>()
        .ok()
}

/// Minimum resident set over several `ps` samples. `ps` RSS jitters upward on
/// noisy hosts; the minimum discards single-sample spikes without hiding sustained
/// growth (full-set materialization stays high across the window).
fn process_rss_kib_min(pid: u32, samples: usize, interval: Duration) -> Option<u64> {
    let mut min = process_rss_kib(pid)?;
    for _ in 1..samples {
        std::thread::sleep(interval);
        if let Some(kib) = process_rss_kib(pid) {
            min = min.min(kib);
        }
    }
    Some(min)
}

/// Peak resident set over several `ps` samples (post-insert settling).
fn process_rss_kib_max(pid: u32, samples: usize, interval: Duration) -> Option<u64> {
    let mut max = process_rss_kib(pid)?;
    for _ in 1..samples {
        std::thread::sleep(interval);
        if let Some(kib) = process_rss_kib(pid) {
            max = max.max(kib);
        }
    }
    Some(max)
}

const CASSANDRA_INSERT_SETTLE_SAMPLES: usize = 6;
const CASSANDRA_INSERT_SETTLE_INTERVAL: Duration = Duration::from_millis(50);

/// After a large Cassandra fixture insert, run one bounded read so storage pages
/// fault before the RSS measurement window (avoids attributing lazy insert RSS
/// to the query under test).
fn settle_cassandra_fixture_rss_after_bounded_read(pid: u32) {
    let _ = process_rss_kib_max(
        pid,
        CASSANDRA_INSERT_SETTLE_SAMPLES,
        CASSANDRA_INSERT_SETTLE_INTERVAL,
    );
}

fn redis_send(addr: std::net::SocketAddr, payload: &[u8]) -> String {
    let mut stream = TcpStream::connect(addr).expect("redis connect");
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
    stream.write_all(payload).expect("write");
    stream.flush().ok();
    let mut buf = vec![0u8; 4096];
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut acc = Vec::new();
    while acc.is_empty() && std::time::Instant::now() < deadline {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => acc.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => panic!("read: {e}"),
        }
    }
    String::from_utf8_lossy(&acc).into_owned()
}

/// Read a complete HTTP response (headers and `Content-Length` body, or until EOF when `Connection: close`).
fn read_http_response(mut stream: TcpStream) -> Vec<u8> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut raw = Vec::new();
    let mut read_chunk = |raw: &mut Vec<u8>| {
        let mut buf = [0u8; 8192];
        loop {
            if Instant::now() > deadline {
                panic!("deadline exceeded waiting for HTTP response");
            }
            match stream.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => {
                    raw.extend_from_slice(&buf[..n]);
                    return;
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => panic!("read: {e}"),
            }
        }
    };
    while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
        let before = raw.len();
        read_chunk(&mut raw);
        if raw.len() == before {
            panic!("connection closed before HTTP headers");
        }
    }
    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 4)
        .expect("headers");
    let header_text = String::from_utf8_lossy(&raw[..header_end]);
    let mut content_length: Option<usize> = None;
    let mut connection_close = false;
    for line in header_text.split("\r\n").skip(1) {
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().ok();
            }
            if name.trim().eq_ignore_ascii_case("connection")
                && value.trim().eq_ignore_ascii_case("close")
            {
                connection_close = true;
            }
        }
    }
    if let Some(len) = content_length {
        while raw.len() < header_end + len {
            let before = raw.len();
            read_chunk(&mut raw);
            if raw.len() == before {
                break;
            }
        }
        raw.truncate(header_end + len);
        return raw;
    }
    if connection_close {
        loop {
            let before = raw.len();
            read_chunk(&mut raw);
            if raw.len() == before {
                break;
            }
        }
    }
    raw
}

/// Read side of [`assert_idle_eof`]: expects EOF or reset once the peer enforced idle.
fn read_expect_idle_close(stream: &mut TcpStream, label: &str) {
    let mut buf = [0u8; 64];
    match stream.read(&mut buf) {
        Ok(0) => {}
        Ok(n) => panic!(
            "{label}: expected idle close (EOF), got {n} bytes {:?}",
            String::from_utf8_lossy(&buf[..n])
        ),
        Err(e)
            if e.kind() == std::io::ErrorKind::WouldBlock
                || e.kind() == std::io::ErrorKind::TimedOut =>
        {
            panic!("{label}: connection stayed open past the idle timeout")
        }
        Err(e)
            if e.kind() == std::io::ErrorKind::ConnectionReset
                || e.kind() == std::io::ErrorKind::BrokenPipe =>
        {
            // Idle close may RST instead of a graceful FIN.
        }
        Err(e) => panic!("{label}: idle read failed: {e}"),
    }
}

/// Assert an idle keep-alive connection closed with EOF inside a bounded read
/// timeout. A read timeout is a failure: the daemon did not enforce the limit.
fn assert_idle_eof(stream: &mut TcpStream, label: &str) {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set idle read timeout");
    read_expect_idle_close(stream, label);
}

/// `031` FR-009, FR-010, FR-021, FR-022, FR-027: production-profile daemons
/// enforce provisioned tenant auth and the same frame/idle limits on live
/// listener paths (no lab `demo`/`demo` fallback). Covers Redis, S3, and WebDAV
/// on one explicitly provisioned principal/access key.
#[test]
fn production_profile_auth_and_limits_apply_on_live_listeners() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let snippet = "protocols {\n  redis { max_frame_bytes 4KiB; idle_timeout 1s; }\n  s3 { max_request_bytes 4KiB; idle_timeout 1s; }\n  webdav { max_request_bytes 4KiB; idle_timeout 1s; }\n}";
    let root = tempfile::tempdir().expect("tempdir");
    kill_stray_daemons_for_cluster_root(root.path());
    let mut cluster = Cluster::create(root.path());
    let idx = cluster.spawn(&NodePlan {
        name: "prod-limits".into(),
        az: "a".into(),
        bootstrap: true,
        seed: None,
        join_token: None,
        production_profile: true,
        transport: lab_transport_for_production_profile(true),
        limit_lab: ProtocolLimitLabOptions {
            protocols_snippet: snippet.into(),
            extra_entrypoints: String::new(),
        },
    });
    cluster.wait_ready(idx);
    cluster.create_committed_container("demo", "redis", "kv", &[0]);
    cluster.create_committed_container("demo", "obj", "object_collection", &[0]);
    let admin = cluster.admin(0);
    admin.provision_tenant_principal_via_admin("tenantlimits", "s3cret-limits", "demo");
    let token = cluster.admin_token().to_string();
    let create_key = serde_json::json!({
        "login": "tenantlimits",
        "namespace": "demo",
        "access_key_id": "AKIAT031LIMIT",
        "secret": "limit-s3-secret",
    });
    let created = admin.post_with_bearer(
        "/v1/access-keys",
        &token,
        &serde_json::to_vec(&create_key).expect("key json"),
    );
    assert!(
        (200..300).contains(&created.status),
        "create access key → {} {}",
        created.status,
        created.text()
    );

    // Redis: lab identity refused; provisioned AUTH succeeds; oversize frame
    // gets the native protocol error; idle connection closes.
    let redis_addr = cluster.redis_addr(0);
    let lab_err = support::redis::auth_only(redis_addr, "demo", "demo").unwrap_err();
    assert!(
        lab_err.contains("WRONGPASS") || lab_err.contains("invalid"),
        "production Redis must refuse lab demo/demo: {lab_err}"
    );
    support::redis::wait_auth_only(
        redis_addr,
        "tenantlimits",
        "s3cret-limits",
        Duration::from_secs(30),
    )
    .expect("provisioned Redis AUTH");
    support::redis::set_with_user_and_quorum(
        redis_addr,
        "tenantlimits",
        "s3cret-limits",
        "prod-limit-key",
        "ok",
        Some("one"),
    )
    .expect("provisioned Redis SET");
    let mut auth_stream = TcpStream::connect(redis_addr).expect("redis connect");
    auth_stream
        .write_all(b"*3\r\n$4\r\nAUTH\r\n$12\r\ntenantlimits\r\n$13\r\ns3cret-limits\r\n")
        .expect("write AUTH");
    drain_redis_handshake(&mut auth_stream);
    let oversize = {
        let mut frame = b"*1\r\n$5000\r\n".to_vec();
        frame.extend_from_slice(&vec![b'x'; 5000]);
        frame
    };
    auth_stream
        .write_all(&oversize)
        .expect("write oversize frame with body");
    auth_stream.flush().ok();
    auth_stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok();
    let mut reply = Vec::new();
    let mut chunk = [0u8; 512];
    let read_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match auth_stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                reply.extend_from_slice(&chunk[..n]);
                if reply.windows(2).any(|w| w == b"\r\n") {
                    break;
                }
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                if Instant::now() > read_deadline {
                    panic!("production Redis oversize frame: no native error reply before timeout")
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => panic!("production Redis oversize read: {e}"),
        }
    }
    let reply_text = String::from_utf8_lossy(&reply);
    assert!(
        reply_text.contains("protocol limit exceeded"),
        "production Redis oversize frame native error: {reply_text}"
    );

    let mut idle_stream = TcpStream::connect(redis_addr).expect("redis idle connect");
    idle_stream
        .write_all(b"*3\r\n$4\r\nAUTH\r\n$12\r\ntenantlimits\r\n$13\r\ns3cret-limits\r\n")
        .expect("write AUTH");
    drain_redis_handshake(&mut idle_stream);
    std::thread::sleep(Duration::from_millis(2500));
    assert_idle_eof(&mut idle_stream, "production Redis");

    // S3: lab credential refused; provisioned SigV4 key authenticates; oversize
    // request returns native limit refusal.
    let s3_addr = cluster.s3_addr(0);
    let lab_s3 = support::s3::signed_get_object(s3_addr, "obj", "probe", "demo", "demo")
        .expect("lab S3 request");
    assert_eq!(lab_s3.status, 403, "production S3 must refuse demo/demo");
    let put = support::s3::signed_put_object(
        s3_addr,
        "obj",
        "prod-limit-obj",
        b"ok",
        "AKIAT031LIMIT",
        "limit-s3-secret",
    )
    .expect("provisioned S3 PUT");
    assert!(
        (200..300).contains(&put.status),
        "provisioned S3 PUT: {} {}",
        put.status,
        String::from_utf8_lossy(put.body())
    );
    let oversize_body = vec![b'x'; 4097];
    let oversize = support::s3::signed_put_object(
        s3_addr,
        "obj",
        "prod-limit-big",
        &oversize_body,
        "AKIAT031LIMIT",
        "limit-s3-secret",
    )
    .expect("provisioned S3 oversize request");
    let oversize_text = String::from_utf8_lossy(oversize.body()).to_string();
    assert!(
        oversize_text.contains("protocol limit exceeded"),
        "production S3 oversize native error (status {}): {oversize_text}",
        oversize.status
    );

    // WebDAV: provisioned Basic auth succeeds; oversize request refused.
    let webdav_addr = cluster.webdav_addr(0);
    let wd = support::webdav::basic_put_provisioned(
        webdav_addr,
        "tenantlimits",
        "s3cret-limits",
        "obj/prod-limit-wd",
        b"ok",
    )
    .expect("provisioned WebDAV PUT");
    assert!(
        (200..300).contains(&wd.status),
        "provisioned WebDAV PUT: {}",
        wd.status
    );
    let wd_big = support::webdav::basic_put_provisioned(
        webdav_addr,
        "tenantlimits",
        "s3cret-limits",
        "obj/prod-limit-big",
        &oversize_body,
    )
    .expect("provisioned WebDAV oversize request");
    let wd_text = String::from_utf8_lossy(wd_big.body()).to_string();
    assert!(
        wd_text.contains("protocol limit exceeded") || wd_text.contains("limit_exceeded"),
        "production WebDAV oversize native error (status {}): {wd_text}",
        wd_big.status
    );
}

#[test]
fn redis_oversize_frame_native_error() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let snippet = "protocols {\n  redis { max_frame_bytes 4KiB; }\n}";
    let (_root, cluster) = boot_one(snippet);
    let pid = cluster.daemon_pid(0);
    let rss_before = process_rss_kib(pid).expect("rss sample before oversize frame");
    let addr = cluster.redis_addr(0);
    // Declared bulk far above `max_frame_bytes` and the full declared body is
    // actually streamed; the daemon must refuse before retaining it.
    const DECLARED_BULK_LEN: u64 = 10_000_000;
    let header = format!("*1\r\n${DECLARED_BULK_LEN}\r\n");
    let mut reader = TcpStream::connect(addr).expect("redis connect");
    reader
        .set_read_timeout(Some(Duration::from_secs(15)))
        .expect("read timeout");
    let mut writer_stream = reader.try_clone().expect("clone stream");
    writer_stream
        .set_write_timeout(Some(Duration::from_secs(15)))
        .expect("write timeout");
    let writer = std::thread::spawn(move || {
        if writer_stream.write_all(header.as_bytes()).is_err() {
            return;
        }
        let chunk = vec![b'x'; 64 * 1024];
        let mut remaining = DECLARED_BULK_LEN as usize;
        while remaining > 0 {
            let n = remaining.min(chunk.len());
            if writer_stream.write_all(&chunk[..n]).is_err() {
                break;
            }
            remaining -= n;
        }
    });
    let mut reply = Vec::new();
    let mut buf = [0u8; 512];
    let read_deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                reply.extend_from_slice(&buf[..n]);
                if reply.windows(2).any(|w| w == b"\r\n") {
                    break;
                }
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                if Instant::now() > read_deadline {
                    panic!("no native redis limit refusal before timeout")
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => panic!("oversize redis read: {e}"),
        }
    }
    let _ = writer.join();
    let reply = String::from_utf8_lossy(&reply).into_owned();
    assert!(
        reply.contains("-ERR protocol limit exceeded"),
        "expected native redis limit refusal, got: {reply}"
    );
    let rss_after = process_rss_kib(pid).expect("rss sample after oversize frame");
    let delta_kib = rss_after.saturating_sub(rss_before);
    // Must not retain declared payload in coordinator RAM (contract: not proportional).
    let proportional_kib = DECLARED_BULK_LEN / 1024;
    let ceiling_kib = (proportional_kib / 10).max(8 * 1024);
    assert!(
        delta_kib < ceiling_kib,
        "RSS grew by {delta_kib} KiB (before {rss_before}, after {rss_after}); \
         expected well below ~10% of declared {DECLARED_BULK_LEN} byte bulk ({proportional_kib} KiB); reply: {reply}"
    );
}

#[test]
fn postgresql_oversize_message() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let snippet = "protocols {\n  postgresql { max_message_bytes 4KiB; }\n}";
    let (_root, cluster) = boot_one(snippet);
    let pid = cluster.daemon_pid(0);
    let rss_before = process_rss_kib(pid).expect("rss before postgresql oversize");
    let addr = cluster.postgresql_addr(0);
    let mut stream = TcpStream::connect(addr).expect("pg connect");
    stream.set_read_timeout(Some(Duration::from_secs(15))).ok();
    stream.write_all(b"\x00\x00\x00\x08\x04\xd2\x16\x2f").ok();
    let mut buf = vec![0u8; 8192];
    let _ = stream.read(&mut buf);
    // Declare a 10_000_000-byte startup packet and stream it. The daemon must
    // refuse at `max_message_bytes` without retaining the declared payload.
    const DECLARED: i32 = 10_000_000;
    let mut header = [0u8; 8];
    header[0..4].copy_from_slice(&DECLARED.to_be_bytes());
    header[4..8].copy_from_slice(&196608i32.to_be_bytes());
    stream.write_all(&header).expect("oversize startup header");
    let chunk = vec![b'x'; 64 * 1024];
    let mut remaining = (DECLARED as usize).saturating_sub(8);
    while remaining > 0 {
        let n = remaining.min(chunk.len());
        if stream.write_all(&chunk[..n]).is_err() {
            break;
        }
        remaining -= n;
    }
    let n = match stream.read(&mut buf) {
        Ok(n) => n,
        Err(e)
            if e.kind() == std::io::ErrorKind::WouldBlock
                || e.kind() == std::io::ErrorKind::TimedOut =>
        {
            panic!("PostgreSQL oversize: no refusal before timeout")
        }
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => 0,
        Err(e) => panic!("PostgreSQL oversize read: {e}"),
    };
    let text = String::from_utf8_lossy(&buf[..n]);
    assert!(
        text.contains("protocol limit exceeded"),
        "expected PG limit refusal: {text}"
    );
    assert_rss_not_proportional(pid, rss_before, DECLARED as u64, "postgresql oversize");
}

#[test]
fn s3_oversize_request() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let snippet = "protocols {\n  s3 { max_request_bytes 4KiB; }\n}";
    let (_root, cluster) = boot_one(snippet);
    let pid = cluster.daemon_pid(0);
    let rss_before = process_rss_kib(pid).expect("rss before s3 oversize");
    let addr = cluster.s3_addr(0);
    let body = vec![b'x'; 4097];
    let resp = s3::signed_put_object(addr, "demo", "big", &body, "demo", "demo")
        .expect("signed oversize put");
    let text = String::from_utf8_lossy(resp.body());
    assert!(
        text.contains("protocol limit exceeded"),
        "expected S3 limit refusal: {} {text}",
        resp.status
    );
    // Declared Content-Length far above the cap: refuse without buffering it.
    const DECLARED: usize = 10_000_000;
    let mut stream = TcpStream::connect(addr).expect("s3 declared oversize");
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .expect("read timeout");
    let head = format!(
        "PUT /demo/declared HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {DECLARED}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(head.as_bytes()).expect("s3 oversize head");
    let chunk = vec![b'x'; 64 * 1024];
    let mut remaining = DECLARED;
    while remaining > 0 {
        let n = remaining.min(chunk.len());
        if stream.write_all(&chunk[..n]).is_err() {
            break;
        }
        remaining -= n;
    }
    let refused = read_refusal_bytes(&mut stream);
    let refused_text = String::from_utf8_lossy(&refused);
    assert!(
        refused_text.contains("protocol limit exceeded"),
        "declared S3 oversize must refuse: {refused_text}"
    );
    assert_rss_not_proportional(pid, rss_before, DECLARED as u64, "s3 oversize");
}

#[test]
fn webdav_oversize_request() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let snippet = "protocols {\n  webdav { max_request_bytes 4KiB; }\n}";
    let (_root, cluster) = boot_one(snippet);
    let pid = cluster.daemon_pid(0);
    let rss_before = process_rss_kib(pid).expect("rss before webdav oversize");
    let addr = cluster.webdav_addr(0);
    let body = vec![b'x'; 4097];
    let mut request = format!(
        "PUT /demo/big HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic ZGVtbzpkZW1v\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    request.extend_from_slice(&body);
    let mut stream = TcpStream::connect(addr).expect("webdav connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .expect("read timeout");
    let _ = stream.write_all(&request);
    let mut buf = vec![0u8; 8192];
    let n = match stream.read(&mut buf) {
        Ok(n) => n,
        Err(e)
            if e.kind() == std::io::ErrorKind::WouldBlock
                || e.kind() == std::io::ErrorKind::TimedOut =>
        {
            panic!("WebDAV oversize: no refusal before timeout")
        }
        Err(e) => panic!("WebDAV oversize read: {e}"),
    };
    let text = String::from_utf8_lossy(&buf[..n]);
    assert!(
        text.contains("protocol limit exceeded") || text.contains("limit_exceeded"),
        "expected WebDAV limit refusal: {text}"
    );

    // A request line with no CRLF must be refused at the 64 KiB head bound.
    let mut unterminated = TcpStream::connect(addr).expect("webdav unterminated");
    unterminated
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    let _ = unterminated.write_all(&vec![b'A'; 70 * 1024]);
    let refused = read_refusal_bytes(&mut unterminated);
    let refused_text = String::from_utf8_lossy(&refused);
    assert!(
        refused_text.contains("413") && refused_text.contains("protocol limit exceeded"),
        "unterminated WebDAV header must be refused at the bound: {refused_text}"
    );

    let mut trailers = b"PUT /demo/trail HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic ZGVtbzpkZW1v\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n0\r\n".to_vec();
    for _ in 0..20 {
        trailers.extend_from_slice(b"X-Trailer: ");
        trailers.extend_from_slice(&[b't'; 4000]);
        trailers.extend_from_slice(b"\r\n");
    }
    trailers.extend_from_slice(b"\r\n");
    let mut trailer_stream = TcpStream::connect(addr).expect("webdav trailer");
    trailer_stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    let _ = trailer_stream.write_all(&trailers);
    let trailer_refused = read_refusal_bytes(&mut trailer_stream);
    let trailer_text = String::from_utf8_lossy(&trailer_refused);
    assert!(
        trailer_text.contains("protocol limit exceeded") || trailer_text.contains("413"),
        "unbounded WebDAV trailers must be refused: {trailer_text}"
    );
    const DECLARED: usize = 10_000_000;
    let mut declared = TcpStream::connect(addr).expect("webdav declared oversize");
    declared
        .set_read_timeout(Some(Duration::from_secs(15)))
        .expect("read timeout");
    let head = format!(
        "PUT /demo/declared HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic ZGVtbzpkZW1v\r\nContent-Length: {DECLARED}\r\nConnection: close\r\n\r\n"
    );
    declared.write_all(head.as_bytes()).expect("webdav oversize head");
    let chunk = vec![b'x'; 64 * 1024];
    let mut remaining = DECLARED;
    while remaining > 0 {
        let n = remaining.min(chunk.len());
        if declared.write_all(&chunk[..n]).is_err() {
            break;
        }
        remaining -= n;
    }
    let declared_refused = read_refusal_bytes(&mut declared);
    let declared_text = String::from_utf8_lossy(&declared_refused);
    assert!(
        declared_text.contains("protocol limit exceeded") || declared_text.contains("limit_exceeded"),
        "declared WebDAV oversize must refuse: {declared_text}"
    );
    assert_rss_not_proportional(pid, rss_before, DECLARED as u64, "webdav oversize");
}

#[cfg(feature = "clickhouse")]
#[test]
fn clickhouse_oversize_body() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let http_port = support::cluster::free_port();
    let snippet = "protocols {\n  clickhouse { max_body_bytes 4KiB; }\n}".to_string();
    let extra = format!(
        "entrypoint clickhouse-http {{ address 127.0.0.1; port {http_port}; handler clickhouse-http; plaintext; }}\n"
    );
    let root = tempfile::tempdir().expect("tempdir");
    let mut cluster = Cluster::create(root.path());
    let idx = cluster.spawn(&NodePlan {
        name: "ch-cap".into(),
        az: "a".into(),
        bootstrap: true,
        seed: None,
        join_token: None,
        production_profile: false,
        transport: TransportLabOptions::default(),
        limit_lab: ProtocolLimitLabOptions {
            protocols_snippet: snippet,
            extra_entrypoints: extra,
        },
    });
    cluster.wait_ready(idx);
    let pid = cluster.daemon_pid(idx);
    let rss_before = process_rss_kib(pid).expect("rss before clickhouse oversize");
    let body = vec![b'x'; 4097];
    let mut request = format!(
        "POST /?query=SELECT%201 HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    request.extend_from_slice(&body);
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], http_port));
    let mut stream = TcpStream::connect(addr).expect("ch http connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .expect("read timeout");
    let _ = stream.write_all(&request);
    let raw = read_http_response(stream);
    let text = String::from_utf8_lossy(&raw);
    assert!(
        text.contains("413") && text.contains("protocol limit exceeded"),
        "expected ClickHouse native 413 limit refusal: {text}"
    );

    let mut unterminated = TcpStream::connect(addr).expect("ch unterminated");
    unterminated
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    let _ = unterminated.write_all(&vec![b'A'; 70 * 1024]);
    let raw = read_refusal_bytes(&mut unterminated);
    let text = String::from_utf8_lossy(&raw);
    assert!(
        text.contains("413") && text.contains("protocol limit exceeded"),
        "unterminated ClickHouse HTTP header must be refused at the bound: {text}"
    );
    const DECLARED: usize = 10_000_000;
    let mut declared = TcpStream::connect(addr).expect("ch declared oversize");
    declared
        .set_read_timeout(Some(Duration::from_secs(15)))
        .expect("read timeout");
    let head = format!(
        "POST /?query=SELECT%201 HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {DECLARED}\r\nConnection: close\r\n\r\n"
    );
    declared.write_all(head.as_bytes()).expect("ch oversize head");
    let chunk = vec![b'x'; 64 * 1024];
    let mut remaining = DECLARED;
    while remaining > 0 {
        let n = remaining.min(chunk.len());
        if declared.write_all(&chunk[..n]).is_err() {
            break;
        }
        remaining -= n;
    }
    let declared_raw = read_refusal_bytes(&mut declared);
    let declared_text = String::from_utf8_lossy(&declared_raw);
    assert!(
        declared_text.contains("413") && declared_text.contains("protocol limit exceeded"),
        "declared ClickHouse oversize must refuse: {declared_text}"
    );
    assert_rss_not_proportional(pid, rss_before, DECLARED as u64, "clickhouse oversize");
}

#[cfg(feature = "clickhouse")]
#[test]
fn clickhouse_http_idle_close_after_handshake() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let http_port = support::cluster::free_port();
    let snippet = "protocols {\n  clickhouse { idle_timeout 1s; }\n}".to_string();
    let extra = format!(
        "entrypoint clickhouse-http {{ address 127.0.0.1; port {http_port}; handler clickhouse-http; plaintext; }}\n"
    );
    let root = tempfile::tempdir().expect("tempdir");
    let mut cluster = Cluster::create(root.path());
    let idx = cluster.spawn(&NodePlan {
        name: "ch-idle".into(),
        az: "a".into(),
        bootstrap: true,
        seed: None,
        join_token: None,
        production_profile: false,
        transport: TransportLabOptions::default(),
        limit_lab: ProtocolLimitLabOptions {
            protocols_snippet: snippet,
            extra_entrypoints: extra,
        },
    });
    cluster.wait_ready(idx);
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], http_port));
    let mut stream = TcpStream::connect(addr).expect("ch http connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("read timeout");
    let req = "GET /?database=demo&query=SELECT%201 HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic ZGVtbzpkZW1v\r\nConnection: keep-alive\r\n\r\n";
    stream.write_all(req.as_bytes()).expect("clickhouse handshake");
    let raw = read_http_message(&mut stream);
    let text = String::from_utf8_lossy(&raw);
    assert!(
        text.starts_with("HTTP/1.1 200") && text.contains('1'),
        "ClickHouse HTTP handshake query failed: {text}"
    );
    std::thread::sleep(Duration::from_millis(2500));
    assert_idle_eof(&mut stream, "ClickHouse HTTP idle");
}

#[cfg(feature = "clickhouse")]
#[test]
fn clickhouse_http_idle_dribble_closes_on_idle() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let http_port = support::cluster::free_port();
    let snippet = "protocols {\n  clickhouse { idle_timeout 1s; }\n}".to_string();
    let extra = format!(
        "entrypoint clickhouse-http {{ address 127.0.0.1; port {http_port}; handler clickhouse-http; plaintext; }}\n"
    );
    let root = tempfile::tempdir().expect("tempdir");
    let mut cluster = Cluster::create(root.path());
    let idx = cluster.spawn(&NodePlan {
        name: "ch-http-dribble".into(),
        az: "a".into(),
        bootstrap: true,
        seed: None,
        join_token: None,
        production_profile: false,
        transport: TransportLabOptions::default(),
        limit_lab: ProtocolLimitLabOptions {
            protocols_snippet: snippet,
            extra_entrypoints: extra,
        },
    });
    cluster.wait_ready(idx);
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], http_port));
    let mut stream = TcpStream::connect(addr).expect("ch http connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("read timeout");
    let req = "GET /?database=demo&query=SELECT%201 HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic ZGVtbzpkZW1v\r\nConnection: keep-alive\r\n\r\n";
    stream.write_all(req.as_bytes()).expect("clickhouse handshake");
    let raw = read_http_message(&mut stream);
    let text = String::from_utf8_lossy(&raw);
    assert!(
        text.starts_with("HTTP/1.1 200") && text.contains('1'),
        "ClickHouse HTTP handshake query failed: {text}"
    );
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("ch http dribble read timeout");
    let dribble_until = Instant::now() + Duration::from_millis(2500);
    dribble_tail(
        &mut stream,
        b"GET /?database=demo&query=SELECT%202 HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic ZGVtbzpkZW1v\r\nConnection: keep-alive\r\n",
        dribble_until,
    );
    read_expect_idle_close(&mut stream, "ClickHouse HTTP post-handshake dribble idle");
}

/// Read one HTTP/1.1 response, including the Content-Length body.
#[cfg(feature = "clickhouse")]
fn read_http_message(stream: &mut TcpStream) -> Vec<u8> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        if let Some(header_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&raw[..header_end]);
            let length = headers.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            });
            if let Some(length) = length {
                if raw.len() >= header_end + 4 + length {
                    raw.truncate(header_end + 4 + length);
                    return raw;
                }
            } else if raw.len() > header_end + 4 {
                return raw;
            }
        }
        let n = stream.read(&mut buf).expect("http response");
        if n == 0 {
            return raw;
        }
        raw.extend_from_slice(&buf[..n]);
    }
}

/// Read until the first complete Redis inline or bulk reply line is present.
fn drain_redis_handshake(stream: &mut TcpStream) {
    let mut acc = Vec::new();
    let mut buf = [0u8; 256];
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("read timeout");
    loop {
        if acc.windows(2).any(|w| w == b"\r\n") {
            return;
        }
        let n = stream.read(&mut buf).expect("handshake read");
        assert!(n > 0, "connection closed during redis handshake");
        acc.extend_from_slice(&buf[..n]);
    }
}

#[test]
fn redis_idle_close_after_handshake() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("protocols {\n  redis { idle_timeout 1s; }\n}");
    let addr = cluster.redis_addr(0);
    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .write_all(b"*3\r\n$4\r\nAUTH\r\n$4\r\ndemo\r\n$4\r\ndemo\r\n")
        .expect("AUTH");
    drain_redis_handshake(&mut stream);
    stream
        .write_all(b"*1\r\n$4\r\nPING\r\n")
        .expect("PING");
    drain_redis_handshake(&mut stream);
    std::thread::sleep(Duration::from_millis(2500));
    assert_idle_eof(&mut stream, "Redis idle");
}

#[test]
fn postgresql_idle_close_after_handshake() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("protocols {\n  postgresql { idle_timeout 1s; }\n}");
    let client = support::postgresql::PgClient::connect(cluster.postgresql_addr(0))
        .expect("postgresql handshake");
    let mut stream = client.into_stream();
    std::thread::sleep(Duration::from_millis(2500));
    assert_idle_eof(&mut stream, "PostgreSQL idle");
}

fn postgresql_startup_packet(user: &str, database: &str) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&196608i32.to_be_bytes());
    body.extend_from_slice(format!("user\0{user}\0database\0{database}\0\0").as_bytes());
    let mut startup = Vec::new();
    startup.extend_from_slice(&((4 + body.len()) as i32).to_be_bytes());
    startup.extend_from_slice(&body);
    startup
}

fn dribble_tail(stream: &mut TcpStream, payload: &[u8], until: Instant) {
    let mut next = 0usize;
    let mut last_send = Instant::now();
    while Instant::now() < until {
        if next < payload.len() && last_send.elapsed() >= Duration::from_millis(400) {
            match stream.write_all(&payload[next..=next]) {
                Ok(()) => {
                    next += 1;
                    last_send = Instant::now();
                }
                Err(_) => break,
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn postgresql_dribble_startup_tail(stream: &mut TcpStream, startup: &[u8], until: Instant) {
    stream
        .write_all(&startup[..8])
        .expect("pg startup v3 prefix");
    dribble_tail(stream, &startup[8..], until);
}

fn postgresql_simple_query_bytes(sql: &str) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(sql.as_bytes());
    payload.push(0);
    let mut out = Vec::new();
    out.push(b'Q');
    out.extend_from_slice(&((4 + payload.len()) as i32).to_be_bytes());
    out.extend_from_slice(&payload);
    out
}

fn cassandra_simple_query_frame(cql: &str) -> Vec<u8> {
    use spacestorage_handler_cassandra::frame::{
        OP_QUERY, VERSION_V4, encode_frame, write_long_string,
    };
    let mut body = Vec::new();
    write_long_string(&mut body, cql);
    body.extend_from_slice(&1u16.to_be_bytes());
    body.push(0);
    encode_frame(VERSION_V4, 1, OP_QUERY, 0, &body)
}

fn cassandra_startup_frame() -> Vec<u8> {
    use spacestorage_handler_cassandra::frame::{
        OP_STARTUP, VERSION_V4, encode_frame, write_string_map,
    };
    let mut body = Vec::new();
    write_string_map(&mut body, &[("CQL_VERSION", "3.4.6")]);
    encode_frame(VERSION_V4, 1, OP_STARTUP, 0, &body)
}

fn cassandra_drain_supported(stream: &mut TcpStream) {
    use spacestorage_handler_cassandra::frame::{try_decode_frame, OP_SUPPORTED};
    let mut buf = bytes::BytesMut::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let mut chunk = [0u8; 4096];
        match stream.read(&mut chunk) {
            Ok(0) => panic!("Cassandra closed before SUPPORTED"),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => panic!("read cassandra handshake: {e}"),
        }
        if let Ok(Some(frame)) = try_decode_frame(&mut buf) {
            assert_eq!(
                frame.opcode, OP_SUPPORTED,
                "expected SUPPORTED during handshake dribble, got {}",
                frame.opcode
            );
            return;
        }
    }
    panic!("timed out waiting for Cassandra SUPPORTED");
}

fn cassandra_complete_options_handshake(stream: &mut TcpStream) {
    use spacestorage_handler_cassandra::frame::{encode_frame, OP_OPTIONS, VERSION_V4};
    let options = encode_frame(VERSION_V4, 1, OP_OPTIONS, 0, &[]);
    stream
        .write_all(&options)
        .expect("cassandra OPTIONS write");
    cassandra_drain_supported(stream);
}

#[test]
fn postgresql_startup_dribble_closes_on_idle() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("protocols {\n  postgresql { idle_timeout 1s; }\n}");
    let addr = cluster.postgresql_addr(0);
    let startup = postgresql_startup_packet("demo", "demo");

    {
        let mut stream = TcpStream::connect(addr).expect("pg stall connect");
        stream
            .write_all(&startup[..8])
            .expect("pg startup v3 prefix");
        std::thread::sleep(Duration::from_millis(2500));
        assert_idle_eof(&mut stream, "PostgreSQL startup stall idle");
    }

    let mut stream = TcpStream::connect(addr).expect("pg dribble connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("pg dribble read timeout");
    let dribble_until = Instant::now() + Duration::from_millis(2500);
    postgresql_dribble_startup_tail(&mut stream, &startup, dribble_until);
    read_expect_idle_close(&mut stream, "PostgreSQL startup dribble idle");
}

#[test]
fn cassandra_startup_dribble_closes_on_idle() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("protocols {\n  cassandra { idle_timeout 1s; }\n}");
    let addr = cluster.cassandra_addr(0);
    let startup = cassandra_startup_frame();

    {
        let mut stream = TcpStream::connect(addr).expect("cassandra stall connect");
        cassandra_complete_options_handshake(&mut stream);
        stream
            .write_all(&startup[..9.min(startup.len())])
            .expect("cassandra STARTUP prefix");
        std::thread::sleep(Duration::from_millis(2500));
        assert_idle_eof(&mut stream, "Cassandra STARTUP stall idle");
    }

    let mut stream = TcpStream::connect(addr).expect("cassandra dribble connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("cassandra dribble read timeout");
    cassandra_complete_options_handshake(&mut stream);
    let dribble_until = Instant::now() + Duration::from_millis(2500);
    dribble_tail(&mut stream, &startup, dribble_until);
    read_expect_idle_close(&mut stream, "Cassandra STARTUP dribble idle");
}

#[test]
fn mongodb_handshake_dribble_closes_on_idle() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("protocols {\n  mongodb { idle_timeout 1s; }\n}");
    let addr = cluster.mongodb_addr(0);
    let client_first = "n,,n=demo,r=handshakeprobe";
    let sasl_start = doc! {
        "saslStart": 1i32,
        "mechanism": "SCRAM-SHA-256",
        "payload": Bson::Binary(bson::Binary {
            subtype: bson::spec::BinarySubtype::Generic,
            bytes: client_first.as_bytes().to_vec(),
        }),
    };
    let frame = mongodb::op_msg_frame(1, sasl_start);

    {
        let mut stream = TcpStream::connect(addr).expect("mongodb stall connect");
        stream
            .write_all(&frame[..16.min(frame.len())])
            .expect("mongodb OP_MSG header for peek");
        std::thread::sleep(Duration::from_millis(2500));
        assert_idle_eof(&mut stream, "MongoDB handshake stall idle");
    }

    let mut stream = TcpStream::connect(addr).expect("mongodb dribble connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("mongodb dribble read timeout");
    stream
        .write_all(&frame[..16.min(frame.len())])
        .expect("mongodb OP_MSG header for peek");
    let dribble_until = Instant::now() + Duration::from_millis(2500);
    dribble_tail(
        &mut stream,
        &frame[16.min(frame.len())..],
        dribble_until,
    );
    read_expect_idle_close(&mut stream, "MongoDB handshake dribble idle");
}

#[test]
fn redis_idle_dribble_closes_on_idle() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("protocols {\n  redis { idle_timeout 1s; }\n}");
    let addr = cluster.redis_addr(0);
    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .write_all(b"*3\r\n$4\r\nAUTH\r\n$4\r\ndemo\r\n$4\r\ndemo\r\n")
        .expect("AUTH");
    drain_redis_handshake(&mut stream);
    stream
        .write_all(b"*1\r\n$4\r\nPING\r\n")
        .expect("PING");
    drain_redis_handshake(&mut stream);
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("redis dribble read timeout");
    let dribble_until = Instant::now() + Duration::from_millis(2500);
    dribble_tail(
        &mut stream,
        b"*1\r\n$4\r\nGET\r\n$3\r\none\r\n",
        dribble_until,
    );
    read_expect_idle_close(&mut stream, "Redis post-handshake dribble idle");
}

#[test]
fn postgresql_idle_dribble_closes_on_idle() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("protocols {\n  postgresql { idle_timeout 1s; }\n}");
    let client = support::postgresql::PgClient::connect(cluster.postgresql_addr(0))
        .expect("postgresql handshake");
    let mut stream = client.into_stream();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("pg dribble read timeout");
    let query = postgresql_simple_query_bytes("SELECT 1");
    let dribble_until = Instant::now() + Duration::from_millis(2500);
    dribble_tail(&mut stream, &query, dribble_until);
    read_expect_idle_close(&mut stream, "PostgreSQL post-handshake dribble idle");
}

#[test]
fn webdav_idle_close_after_handshake() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("protocols {\n  webdav { idle_timeout 1s; }\n}");
    let mut stream = TcpStream::connect(cluster.webdav_addr(0)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok();
    let req = "OPTIONS / HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic ZGVtbzpkZW1v\r\nConnection: keep-alive\r\n\r\n";
    stream.write_all(req.as_bytes()).expect("webdav handshake");
    let mut raw = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        let n = stream.read(&mut buf).expect("webdav response");
        if n == 0 {
            panic!("WebDAV closed before completing first response");
        }
        raw.extend_from_slice(&buf[..n]);
        if raw.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    std::thread::sleep(Duration::from_millis(2500));
    assert_idle_eof(&mut stream, "WebDAV idle");
}

#[test]
fn s3_idle_close_after_handshake() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("protocols {\n  s3 { idle_timeout 1s; }\n}");
    let addr = cluster.s3_addr(0);
    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok();
    let (amz_date, credential_date) = spacestorage_handler_s3::amz_now();
    let payload_hash = {
        use sha2::{Digest, Sha256};
        Sha256::digest(b"")
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    let headers = [
        ("host", "127.0.0.1"),
        ("x-amz-date", amz_date.as_str()),
        ("x-amz-content-sha256", payload_hash.as_str()),
    ];
    let signed = spacestorage_handler_s3::SigV4Request {
        method: "GET",
        uri_path: "/demo/idle-probe",
        query: None,
        headers: &headers,
        payload_hash: &payload_hash,
    };
    let authorization = spacestorage_handler_s3::sign_request(
        "demo",
        "demo",
        &signed,
        &amz_date,
        &credential_date,
        "us-east-1",
        "s3",
        &["host", "x-amz-date", "x-amz-content-sha256"],
    );
    let head = format!(
        "GET /demo/idle-probe HTTP/1.1\r\n\
         Host: 127.0.0.1\r\n\
         x-amz-date: {amz_date}\r\n\
         x-amz-content-sha256: {payload_hash}\r\n\
         Authorization: {authorization}\r\n\
         Connection: keep-alive\r\n\r\n"
    );
    stream.write_all(head.as_bytes()).expect("write request");
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = stream.read(&mut buf).expect("read response");
        if n == 0 {
            panic!("S3 closed before completing first response");
        }
        raw.extend_from_slice(&buf[..n]);
        if raw.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    std::thread::sleep(Duration::from_millis(2500));
    assert_idle_eof(&mut stream, "S3 idle");
}

#[test]
fn s3_idle_dribble_closes_on_idle() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("protocols {\n  s3 { idle_timeout 1s; }\n}");
    let addr = cluster.s3_addr(0);
    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok();
    let (amz_date, credential_date) = spacestorage_handler_s3::amz_now();
    let payload_hash = {
        use sha2::{Digest, Sha256};
        Sha256::digest(b"")
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    let headers = [
        ("host", "127.0.0.1"),
        ("x-amz-date", amz_date.as_str()),
        ("x-amz-content-sha256", payload_hash.as_str()),
    ];
    let signed = spacestorage_handler_s3::SigV4Request {
        method: "GET",
        uri_path: "/demo/idle-probe",
        query: None,
        headers: &headers,
        payload_hash: &payload_hash,
    };
    let authorization = spacestorage_handler_s3::sign_request(
        "demo",
        "demo",
        &signed,
        &amz_date,
        &credential_date,
        "us-east-1",
        "s3",
        &["host", "x-amz-date", "x-amz-content-sha256"],
    );
    let head = format!(
        "GET /demo/idle-probe HTTP/1.1\r\n\
         Host: 127.0.0.1\r\n\
         x-amz-date: {amz_date}\r\n\
         x-amz-content-sha256: {payload_hash}\r\n\
         Authorization: {authorization}\r\n\
         Connection: keep-alive\r\n\r\n"
    );
    stream.write_all(head.as_bytes()).expect("write request");
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = stream.read(&mut buf).expect("read response");
        if n == 0 {
            panic!("S3 closed before completing first response");
        }
        raw.extend_from_slice(&buf[..n]);
        if raw.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("s3 dribble read timeout");
    let dribble_until = Instant::now() + Duration::from_millis(2500);
    dribble_tail(
        &mut stream,
        b"GET /demo/dribble-probe HTTP/1.1\r\nHost: 127.0.0.1\r\nx-amz-date: ",
        dribble_until,
    );
    read_expect_idle_close(&mut stream, "S3 post-handshake dribble idle");
}

#[test]
fn webdav_idle_dribble_closes_on_idle() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("protocols {\n  webdav { idle_timeout 1s; }\n}");
    let mut stream = TcpStream::connect(cluster.webdav_addr(0)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok();
    let req = "OPTIONS / HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic ZGVtbzpkZW1v\r\nConnection: keep-alive\r\n\r\n";
    stream.write_all(req.as_bytes()).expect("webdav handshake");
    let mut raw = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        let n = stream.read(&mut buf).expect("webdav response");
        if n == 0 {
            panic!("WebDAV closed before completing first response");
        }
        raw.extend_from_slice(&buf[..n]);
        if raw.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("webdav dribble read timeout");
    let dribble_until = Instant::now() + Duration::from_millis(2500);
    dribble_tail(
        &mut stream,
        b"PROPFIND / HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic ZGVtbzpkZW1v\r\nDepth: 0\r\nContent-Length: 0\r\nConnection: keep-alive\r\n",
        dribble_until,
    );
    read_expect_idle_close(&mut stream, "WebDAV post-handshake dribble idle");
}

/// Read one HTTP/1.1 response on a keep-alive connection.
fn read_webdav_response(stream: &mut TcpStream) -> Vec<u8> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        if let Some(header_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&raw[..header_end]);
            let length = headers.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            });
            if let Some(length) = length {
                if raw.len() >= header_end + 4 + length {
                    raw.truncate(header_end + 4 + length);
                    return raw;
                }
            } else {
                return raw;
            }
        }
        let n = stream.read(&mut buf).expect("webdav response read");
        if n == 0 {
            return raw;
        }
        raw.extend_from_slice(&buf[..n]);
    }
}

fn webdav_on_connection(stream: &mut TcpStream, req: &str) -> Vec<u8> {
    stream.write_all(req.as_bytes()).expect("webdav write");
    read_webdav_response(stream)
}

/// `031` FR-022: minute `idle_timeout` values reach the live WebDAV listener.
#[test]
fn webdav_idle_timeout_minute_units_close_before_two_minute_default() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("protocols {\n  webdav { idle_timeout 1m; }\n}");
    let mut stream = TcpStream::connect(cluster.webdav_addr(0)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok();
    let handshake = "OPTIONS / HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic ZGVtbzpkZW1v\r\nConnection: keep-alive\r\n\r\n";
    let _ = webdav_on_connection(&mut stream, handshake);
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("dribble read timeout");
    let dribble_until = Instant::now() + Duration::from_millis(500);
    dribble_tail(
        &mut stream,
        b"PROPFIND / HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic ZGVtbzpkZW1v\r\nDepth: 0\r\nContent-Length: 0\r\nConnection: keep-alive\r\n",
        dribble_until,
    );
    std::thread::sleep(Duration::from_secs(75));
    read_expect_idle_close(
        &mut stream,
        "WebDAV idle_timeout 1m must close before ignored 2m default",
    );
}

#[test]
fn webdav_idle_timeout_3m_stays_open_within_three_seconds() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("protocols {\n  webdav { idle_timeout 3m; }\n}");
    let mut stream = TcpStream::connect(cluster.webdav_addr(0)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok();
    let handshake = "OPTIONS / HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic ZGVtbzpkZW1v\r\nConnection: keep-alive\r\n\r\n";
    let _ = webdav_on_connection(&mut stream, handshake);
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("dribble read timeout");
    let dribble_until = Instant::now() + Duration::from_millis(500);
    dribble_tail(
        &mut stream,
        b"PROPFIND / HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic ZGVtbzpkZW1v\r\nDepth: 0\r\nContent-Length: 0\r\nConnection: keep-alive\r\n",
        dribble_until,
    );
    std::thread::sleep(Duration::from_secs(3));
    let mut buf = [0u8; 16];
    match stream.read(&mut buf) {
        Ok(0) => panic!("WebDAV idle_timeout 3m: connection closed within three seconds"),
        Ok(_) => {}
        Err(e)
            if e.kind() == std::io::ErrorKind::WouldBlock
                || e.kind() == std::io::ErrorKind::TimedOut =>
        {}
        Err(e) => panic!("unexpected read: {e}"),
    }
}

#[test]
fn webdav_idle_timeout_seconds_still_close_on_time() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("protocols {\n  webdav { idle_timeout 5s; }\n}");
    let mut stream = TcpStream::connect(cluster.webdav_addr(0)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok();
    let handshake = "OPTIONS / HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic ZGVtbzpkZW1v\r\nConnection: keep-alive\r\n\r\n";
    let _ = webdav_on_connection(&mut stream, handshake);
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .expect("dribble read timeout");
    let dribble_until = Instant::now() + Duration::from_millis(500);
    dribble_tail(
        &mut stream,
        b"PROPFIND / HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic ZGVtbzpkZW1v\r\nDepth: 0\r\nContent-Length: 0\r\nConnection: keep-alive\r\n",
        dribble_until,
    );
    std::thread::sleep(Duration::from_secs(6));
    read_expect_idle_close(&mut stream, "WebDAV idle_timeout 5s");
}

/// `031` FR-022 / FR-027: a declared request body must idle-close when the
/// client stops sending bytes within `idle_timeout`.
#[test]
fn webdav_put_stalled_body_closes_on_idle() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("protocols {\n  webdav { idle_timeout 1s; }\n}");
    let mut stream = TcpStream::connect(cluster.webdav_addr(0)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok();
    let head = "PUT /demo/stall-body HTTP/1.1\r\n\
                Host: 127.0.0.1\r\n\
                Authorization: Basic ZGVtbzpkZW1v\r\n\
                Content-Length: 10\r\n\
                Connection: close\r\n\r\n";
    stream.write_all(head.as_bytes()).expect("write stalled PUT head");
    std::thread::sleep(Duration::from_millis(2500));
    assert_idle_eof(&mut stream, "WebDAV stalled PUT body idle");
}

/// `031` FR-022 / FR-026: collection MOVE must not abort solely because
/// `idle_timeout` elapsed while the server is still processing the request.
#[test]
fn webdav_collection_move_survives_idle_timeout_while_in_progress() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("protocols {\n  webdav { idle_timeout 1s; }\n}");
    let mut stream = TcpStream::connect(cluster.webdav_addr(0)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(180)))
        .expect("read timeout");
    let auth = "Authorization: Basic ZGVtbzpkZW1v\r\n";
    let _ = webdav_on_connection(
        &mut stream,
        &format!(
            "OPTIONS / HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}Connection: keep-alive\r\n\r\n"
        ),
    );
    assert!(
        webdav_on_connection(
            &mut stream,
            &format!(
                "MKCOL /demo/mvidle-src HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}Connection: keep-alive\r\nContent-Length: 0\r\n\r\n"
            ),
        )
        .windows(12)
        .any(|w| w == b"HTTP/1.1 201" || w == b"HTTP/1.1 405"),
        "MKCOL source"
    );
    assert!(
        webdav_on_connection(
            &mut stream,
            &format!(
                "MKCOL /demo/mvidle-dst HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}Connection: keep-alive\r\nContent-Length: 0\r\n\r\n"
            ),
        )
        .windows(12)
        .any(|w| w == b"HTTP/1.1 201" || w == b"HTTP/1.1 405"),
        "MKCOL destination"
    );
    for i in 0..300 {
        let path = format!("/demo/mvidle-src/m{i:04}");
        let put = format!(
            "PUT {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}Connection: keep-alive\r\nContent-Length: 1\r\n\r\nx"
        );
        let resp = webdav_on_connection(&mut stream, &put);
        assert!(
            resp.windows(12).any(|w| w == b"HTTP/1.1 201" || w == b"HTTP/1.1 204"),
            "PUT {path}: {}",
            String::from_utf8_lossy(&resp)
        );
    }
    let started = Instant::now();
    let move_req = format!(
        "MOVE /demo/mvidle-src/ HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}Destination: http://127.0.0.1/demo/mvidle-dst/\r\nOverwrite: T\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
    );
    stream.write_all(move_req.as_bytes()).expect("MOVE write");
    let move_resp = read_http_response(stream);
    assert!(
        started.elapsed() >= Duration::from_millis(900),
        "MOVE should exceed 1s idle_timeout while working: {:?}",
        started.elapsed()
    );
    let text = String::from_utf8_lossy(&move_resp);
    assert!(
        text.contains("HTTP/1.1 201")
            || text.contains("HTTP/1.1 204")
            || text.contains("HTTP/1.1 207"),
        "MOVE must return an HTTP status, not an idle close: {text}"
    );
}

/// `031` FR-027: S3 `ListMultipartUploads` honors `max-uploads` and markers on
/// the live listener.
#[test]
fn s3_list_multipart_uploads_honors_max_uploads() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("protocols {\n  s3 { idle_timeout 60s; }\n}");
    let addr = cluster.s3_addr(0);
    assert!(
        (200..300).contains(
            &s3::signed_request(addr, "PUT", "/mpulist", None, b"", "demo", "demo")
                .expect("create bucket")
                .status
        ),
        "create bucket"
    );
    for i in 0..12 {
        let key = format!("k{i:02}");
        let path = format!("/mpulist/{key}");
        let init = s3::signed_request(addr, "POST", &path, Some("uploads"), b"", "demo", "demo")
            .expect("init multipart");
        assert!(
            (200..300).contains(&init.status),
            "init {key}: {}",
            String::from_utf8_lossy(init.body())
        );
    }
    let page1 = s3::signed_request(
        addr,
        "GET",
        "/mpulist",
        Some("uploads&max-uploads=2"),
        b"",
        "demo",
        "demo",
    )
    .expect("list page1");
    let xml1 = String::from_utf8_lossy(page1.body());
    assert_eq!(xml1.matches("<Upload>").count(), 2, "{xml1}");
    assert!(xml1.contains("<IsTruncated>true</IsTruncated>"), "{xml1}");
    let next_key = xml1
        .split("<NextKeyMarker>")
        .nth(1)
        .and_then(|rest| rest.split("</NextKeyMarker>").next())
        .expect("next key");
    let next_id = xml1
        .split("<NextUploadIdMarker>")
        .nth(1)
        .and_then(|rest| rest.split("</NextUploadIdMarker>").next())
        .expect("next id");
    let page2 = s3::signed_request(
        addr,
        "GET",
        "/mpulist",
        Some(&format!(
            "uploads&max-uploads=2&key-marker={next_key}&upload-id-marker={next_id}"
        )),
        b"",
        "demo",
        "demo",
    )
    .expect("list page2");
    let xml2 = String::from_utf8_lossy(page2.body());
    assert_eq!(xml2.matches("<Upload>").count(), 2, "{xml2}");
    assert!(
        !xml2.contains(&format!("<Key>{next_key}</Key>")),
        "continuation must not repeat the prior page: {xml2}"
    );

    fn upload_keys_in_list_multipart_xml(xml: &str) -> Vec<String> {
        let mut keys = Vec::new();
        for cap in xml.match_indices("<Upload><Key>") {
            let after = &xml[cap.0 + "<Upload><Key>".len()..];
            let key = after
                .split("</Key>")
                .next()
                .expect("closed Upload Key tag")
                .to_string();
            keys.push(key);
        }
        keys
    }

    let mut seen = std::collections::BTreeSet::new();
    let mut xml = xml1.to_string();
    loop {
        for key in upload_keys_in_list_multipart_xml(&xml) {
            seen.insert(key);
        }
        if !xml.contains("<IsTruncated>true</IsTruncated>") {
            break;
        }
        let key_marker = xml
            .split("<NextKeyMarker>")
            .nth(1)
            .and_then(|rest| rest.split("</NextKeyMarker>").next())
            .expect("next key on truncated page")
            .to_string();
        let upload_id_marker = xml
            .split("<NextUploadIdMarker>")
            .nth(1)
            .and_then(|rest| rest.split("</NextUploadIdMarker>").next())
            .expect("next upload id on truncated page")
            .to_string();
        let cont = s3::signed_request(
            addr,
            "GET",
            "/mpulist",
            Some(&format!(
                "uploads&max-uploads=2&key-marker={key_marker}&upload-id-marker={upload_id_marker}"
            )),
            b"",
            "demo",
            "demo",
        )
        .expect("list continuation");
        xml = String::from_utf8_lossy(cont.body()).into_owned();
    }
    let expected: std::collections::BTreeSet<_> = (0..12).map(|i| format!("k{i:02}")).collect();
    assert_eq!(
        seen, expected,
        "full walk must return every multipart upload once"
    );
}

/// `031` FR-027: `ListMultipartUploads` must answer one page without retaining
/// every upload for the bucket.
#[test]
fn s3_list_multipart_uploads_first_page_bounded_memory() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("protocols {\n  s3 { idle_timeout 60s; }\n}");
    let pid = cluster.daemon_pid(0);
    let addr = cluster.s3_addr(0);
    assert!(
        (200..300).contains(
            &s3::signed_request(addr, "PUT", "/mpulistrss", None, b"", "demo", "demo")
                .expect("create bucket")
                .status
        ),
        "create bucket"
    );
    let pad = "k".repeat(S3_LIST_KEY_BYTES.saturating_sub(16));
    for i in 0..S3_LIST_KEYS {
        let key = format!("obj/{i:05}-{pad}");
        let init = s3::signed_request(
            addr,
            "POST",
            &format!("/mpulistrss/{key}"),
            Some("uploads"),
            b"",
            "demo",
            "demo",
        )
        .expect("init multipart");
        assert!(
            (200..300).contains(&init.status),
            "mpu init {i}: {} {}",
            init.status,
            String::from_utf8_lossy(init.body())
        );
    }

    assert_pagination_rss_bounded(pid, S3_LIST_KEYS, S3_LIST_KEY_BYTES, || {
        let resp = s3::signed_request(
            addr,
            "GET",
            "/mpulistrss",
            Some("uploads&max-uploads=10"),
            b"",
            "demo",
            "demo",
        )
        .expect("list multipart uploads");
        assert_eq!(
            resp.status,
            200,
            "{}",
            String::from_utf8_lossy(resp.body())
        );
        let body = String::from_utf8_lossy(resp.body());
        assert_eq!(body.matches("<Upload>").count(), 10, "{body}");
        assert!(
            body.contains("<IsTruncated>true</IsTruncated>"),
            "fixture larger than one page: {body}"
        );
    });
}

const FIXTURE_KEYS: usize = 40;
const CATALOG_FIXTURE: usize = 40;
const PAGE_LIMIT: usize = 10;
/// Per-record payload size so a full fixture collect exceeds the RSS ceiling while
/// one paginated page stays under it (`031` T084).
const PAGINATION_RECORD_BYTES: usize = 128 * 1024;
/// Wide `Container.schema` committed via console `CREATE TABLE` (names are short
/// in the UI JSON page; schema is materialized on the catalog pagination path).
const CATALOG_SCHEMA_COLUMNS: usize = 110;
const CATALOG_COLUMN_NAME_PAD: usize = 1150;

fn pagination_blob() -> Vec<u8> {
    vec![b'x'; PAGINATION_RECORD_BYTES]
}

fn catalog_schema_materialized_bytes_per_container() -> usize {
    CATALOG_SCHEMA_COLUMNS * (CATALOG_COLUMN_NAME_PAD + 8) + 400
}

fn catalog_fat_create_table_sql(table: &str) -> String {
    let pad = "x".repeat(CATALOG_COLUMN_NAME_PAD);
    let cols: Vec<String> = (0..CATALOG_SCHEMA_COLUMNS)
        .map(|i| format!("c{i:03}_{pad} text"))
        .collect();
    format!("CREATE TABLE {table} ({})", cols.join(", "))
}

/// Bounded-memory contract for pagination (`quickstart.md` §6): RSS delta must
/// stay well below naive full-set materialization on the coordinator path under test.
fn assert_pagination_rss_bounded(
    pid: u32,
    key_count: usize,
    materialized_bytes_per_record: usize,
    run: impl FnOnce(),
) {
    let page_kib = PAGE_LIMIT.saturating_mul(materialized_bytes_per_record) / 1024;
    // One paginated path may allocate response buffers and caches; materializing
    // every fixture row on this path should exceed ~two pages of RSS growth.
    // ~two pages of row payload plus allocator / stored-block read slop on paths
    // that still walk a full match set (OpenSearch lexical collect).
    let ceiling_kib = (page_kib.saturating_mul(2) + 2176) as u64;
    assert_pagination_rss_bounded_with_ceiling(
        pid,
        key_count,
        materialized_bytes_per_record,
        ceiling_kib,
        run,
    );
}

fn assert_pagination_rss_bounded_with_ceiling(
    pid: u32,
    key_count: usize,
    materialized_bytes_per_record: usize,
    ceiling_kib: u64,
    run: impl FnOnce(),
) {
    let page_kib = PAGE_LIMIT.saturating_mul(materialized_bytes_per_record) / 1024;
    let naive_kib = key_count.saturating_mul(materialized_bytes_per_record) / 1024;
    assert!(
        naive_kib as u64 > ceiling_kib,
        "fixture must be large enough that full-set materialization on this path \
         ({naive_kib} KiB = {key_count} × {materialized_bytes_per_record} B) exceeds \
         ceiling {ceiling_kib} KiB — otherwise the bounded-memory check cannot fail"
    );
    const RSS_BEFORE_SAMPLES: usize = 3;
    const RSS_AFTER_SAMPLES: usize = 5;
    const RSS_BEFORE_INTERVAL: Duration = Duration::from_millis(25);
    const RSS_AFTER_INTERVAL: Duration = Duration::from_millis(50);
    let rss_before = process_rss_kib_min(pid, RSS_BEFORE_SAMPLES, RSS_BEFORE_INTERVAL)
        .expect("rss before pagination");
    run();
    let rss_after = process_rss_kib_min(pid, RSS_AFTER_SAMPLES, RSS_AFTER_INTERVAL)
        .expect("rss after pagination");
    let delta_kib = rss_after.saturating_sub(rss_before);
    assert!(
        delta_kib < ceiling_kib,
        "coordinator RSS grew by {delta_kib} KiB on a {key_count}-key fixture \
         (before {rss_before}, after {rss_after}); ceiling {ceiling_kib} KiB \
         (one-page ~{page_kib} KiB + naive full-set ~{naive_kib} KiB @ \
         {materialized_bytes_per_record} B/row materialized) — \
         likely coordinator materialized well beyond the first page"
    );
}

#[test]
fn pubsub_slow_subscriber_disconnected() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let snippet = "protocols {\n  redis { pubsub_queue_depth 1; }\n}";
    let (_root, cluster) = boot_one(snippet);
    let addr = cluster.redis_addr(0);
    let mut slow = TcpStream::connect(addr).expect("slow connect");
    slow.write_all(b"*3\r\n$4\r\nAUTH\r\n$4\r\ndemo\r\n$4\r\ndemo\r\n")
        .unwrap();
    drain_redis_handshake(&mut slow);
    slow.write_all(b"*2\r\n$9\r\nSUBSCRIBE\r\n$2\r\nch\r\n")
        .unwrap();
    drain_redis_handshake(&mut slow);
    // Deliberately never read publish pushes on `slow` — outbound queue saturates.

    let mut fast = TcpStream::connect(addr).expect("fast connect");
    fast.write_all(b"*3\r\n$4\r\nAUTH\r\n$4\r\ndemo\r\n$4\r\ndemo\r\n")
        .unwrap();
    drain_redis_handshake(&mut fast);
    fast.write_all(b"*2\r\n$9\r\nSUBSCRIBE\r\n$2\r\nch\r\n")
        .unwrap();
    drain_redis_handshake(&mut fast);

    let mut pub_conn = TcpStream::connect(addr).expect("pub connect");
    pub_conn
        .write_all(b"*3\r\n$4\r\nAUTH\r\n$4\r\ndemo\r\n$4\r\ndemo\r\n")
        .unwrap();
    drain_redis_handshake(&mut pub_conn);
    fast.set_read_timeout(Some(Duration::from_millis(200))).ok();
    let payload = "x".repeat(32 * 1024);
    let mut saw_two_subscribers = false;
    let mut disconnected = false;
    for i in 0..256 {
        let frame = format!(
            "*3\r\n$7\r\nPUBLISH\r\n$2\r\nch\r\n${}\r\n{}\r\n",
            payload.len(),
            payload
        );
        pub_conn.write_all(frame.as_bytes()).unwrap();
        if i % 16 == 15 {
            drain_redis_handshake(&mut pub_conn);
        }
        let mut scratch = [0u8; 8192];
        while fast.read(&mut scratch).unwrap_or(0) > 0 {}
        let subscribers = match command(addr, &["PUBSUB", "NUMSUB", "ch"]).expect("NUMSUB") {
            RespReply::Array(items) => items,
            other => panic!("unexpected NUMSUB reply: {other:?}"),
        };
        if let Some(RespReply::Integer(n)) = subscribers.get(1) {
            if *n == 2 {
                saw_two_subscribers = true;
            }
            if saw_two_subscribers && *n == 1 {
                disconnected = true;
                break;
            }
        }
    }
    assert!(
        disconnected,
        "slow subscriber should be disconnected after saturating pubsub queue \
         (saw_two_subscribers={saw_two_subscribers})"
    );

    let conf = std::fs::read_to_string(_root.path().join("limit-node/node.conf"))
        .unwrap_or_default();
    assert!(
        conf.contains("pubsub_queue_depth 1"),
        "harness config missing pubsub cap: {conf}"
    );
    let doc = spacestorage_config::parser::parse(&conf, "node.conf").expect("parse node.conf");
    let resolved =
        spacestorage_config::resolve::resolve(&doc, "node.conf", &[]).expect("resolve node.conf");
    assert_eq!(
        resolved.protocols.redis.pubsub_queue_depth, 1,
        "resolved pubsub_queue_depth"
    );
    let metrics = cluster.admin(0).metrics_text();
    assert!(
        metrics.contains("spacestorage_redis_pubsub_slow_disconnect_total"),
        "expected slow-disconnect counter family in scrape: {metrics}"
    );
    assert!(
        metrics
            .lines()
            .find(|line| {
                line.starts_with("spacestorage_redis_pubsub_slow_disconnect_total ")
            })
            .is_some_and(|line| {
                line.split_whitespace()
                    .nth(1)
                    .and_then(|v| v.parse::<u64>().ok())
                    .is_some_and(|n| n >= 1)
            }),
        "expected slow-disconnect counter >= 1: {metrics}"
    );

    let frame = "*3\r\n$7\r\nPUBLISH\r\n$2\r\nch\r\n$6\r\nverify\r\n";
    pub_conn.write_all(frame.as_bytes()).unwrap();
    drain_redis_handshake(&mut pub_conn);
    fast.set_read_timeout(Some(Duration::from_secs(2))).ok();
    let mut buf = [0u8; 4096];
    let mut got = 0;
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while got == 0 && std::time::Instant::now() < deadline {
        match fast.read(&mut buf) {
            Ok(n) if n > 0 => got = n,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => panic!("fast subscriber read: {e}"),
            Ok(_) => {}
        }
    }
    assert!(got > 0, "fast subscriber should still get messages");
}
/// Cold first page of an unbounded sorted find, with no prior find warmup on the
/// same daemon (`031` INV-006). The composite test warms RSS before this window.
#[test]
fn mongodb_find_unbounded_sorted_cold_first_page_bounded() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, mut cluster) = boot_one("");
    let pid = cluster.daemon_pid(0);
    let mongo = cluster.mongodb_addr(0);
    cluster.create_committed_container("demo", "pagekv", "document_store", &[0]);
    mongodb::seed_binary_documents(
        mongo,
        "demo",
        "pagekv",
        FIXTURE_KEYS,
        PAGINATION_RECORD_BYTES,
    )
    .expect("seed mongodb documents");
    let page_kib = PAGE_LIMIT * PAGINATION_RECORD_BYTES / 1024;
    let ceiling_kib = (page_kib * 2 + 512) as u64;
    assert_pagination_rss_bounded_with_ceiling(
        pid,
        FIXTURE_KEYS,
        PAGINATION_RECORD_BYTES,
        ceiling_kib,
        || {
            let find = doc! {
                "find": "pagekv",
                "filter": {},
                "sort": { "_id": -1i32 },
                "batchSize": PAGE_LIMIT as i32,
            };
            let first = mongodb::command(mongo, "demo", find.clone())
                .expect("cold unbounded sorted first page");
            let batch = first
                .get_document("cursor")
                .expect("cursor")
                .get_array("firstBatch")
                .expect("firstBatch");
            assert_eq!(batch.len(), PAGE_LIMIT, "cold first page size");
            let cursor_id = first
                .get_document("cursor")
                .expect("cursor")
                .get_i64("id")
                .expect("cursor id");
            assert_ne!(cursor_id, 0, "cold first page keeps a live cursor");
            let ids: Vec<String> = batch
                .iter()
                .map(|row| {
                    row.as_document()
                        .expect("row")
                        .get_str("_id")
                        .expect("_id")
                        .to_string()
                })
                .collect();
            let expected: Vec<String> = (0..PAGE_LIMIT)
                .map(|i| format!("k{:04}", FIXTURE_KEYS - 1 - i))
                .collect();
            assert_eq!(ids, expected, "cold descending first page order");
            for row in batch {
                let row = row.as_document().expect("row document");
                match row.get("value") {
                    Some(Bson::Binary(binary)) => {
                        assert_eq!(binary.bytes.len(), PAGINATION_RECORD_BYTES)
                    }
                    other => panic!("cold first page row must carry full value, got {other:?}"),
                }
            }
        },
    );
}

#[test]
fn mongodb_find_first_page_bounded() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, mut cluster) = boot_one("");
    let pid = cluster.daemon_pid(0);
    let mongo = cluster.mongodb_addr(0);
    cluster.create_committed_container("demo", "pagekv", "document_store", &[0]);
    mongodb::seed_binary_documents(
        mongo,
        "demo",
        "pagekv",
        FIXTURE_KEYS,
        PAGINATION_RECORD_BYTES,
    )
    .expect("seed mongodb documents");
    let page_kib = PAGE_LIMIT * PAGINATION_RECORD_BYTES / 1024;
    // Tight ceiling: two pages of row payload plus response/allocator slack.
    // Full-set materialization (40 × 128 KiB = 5120 KiB) exceeds it.
    let ceiling_kib = (page_kib * 2 + 512) as u64;
    assert_pagination_rss_bounded_with_ceiling(
        pid,
        FIXTURE_KEYS,
        PAGINATION_RECORD_BYTES,
        ceiling_kib,
        || {
            let find = doc! {
                "find": "pagekv",
                "filter": {},
                "limit": PAGE_LIMIT as i64,
                "batchSize": 5i32,
            };
            let (rows, batch_sizes, cursor_ids) =
                mongodb::find_walk(mongo, "demo", "pagekv", find, 5)
                    .expect("find + getMore walk");
            assert_eq!(batch_sizes, vec![5, 5], "first page then continuation");
            assert_eq!(cursor_ids.len(), 2, "cursor id per response");
            assert_ne!(cursor_ids[0], 0, "partial first page keeps a live cursor");
            assert_eq!(cursor_ids[1], 0, "final batch closes the cursor");
            assert_eq!(rows.len(), PAGE_LIMIT, "total rows");
            let ids: Vec<String> = rows
                .iter()
                .map(|row| row.get_str("_id").expect("_id").to_string())
                .collect();
            let expected: Vec<String> = (0..PAGE_LIMIT).map(|i| format!("k{i:04}")).collect();
            assert_eq!(ids, expected, "page correctness and continuation order");
            for row in &rows {
                match row.get("value") {
                    Some(Bson::Binary(binary)) => {
                        assert_eq!(binary.bytes.len(), PAGINATION_RECORD_BYTES)
                    }
                    other => panic!("expected binary value, got {other:?}"),
                }
            }
        },
    );

    // Sorted find with limit must also use bounded top-K selection rather than
    // materializing and sorting the full matching set (`FR-024`, `INV-006`).
    // No projection: a violating full-set sort would hold all 40 × 128 KiB
    // documents and exceed the ceiling.
    assert_pagination_rss_bounded_with_ceiling(
        pid,
        FIXTURE_KEYS,
        PAGINATION_RECORD_BYTES,
        ceiling_kib,
        || {
            let find = doc! {
                "find": "pagekv",
                "filter": {},
                "sort": { "_id": -1i32 },
                "limit": PAGE_LIMIT as i64,
                "batchSize": 5i32,
            };
            let (rows, batch_sizes, cursor_ids) =
                mongodb::find_walk(mongo, "demo", "pagekv", find, 5)
                    .expect("sorted find + getMore walk");
            assert_eq!(batch_sizes, vec![5, 5], "sorted first page then continuation");
            assert_ne!(cursor_ids[0], 0, "sorted partial page keeps a live cursor");
            assert_eq!(cursor_ids[1], 0, "sorted final batch closes the cursor");
            assert_eq!(rows.len(), PAGE_LIMIT, "sorted total rows");
            let ids: Vec<String> = rows
                .iter()
                .map(|row| row.get_str("_id").expect("_id").to_string())
                .collect();
            let expected: Vec<String> = (0..PAGE_LIMIT)
                .map(|i| format!("k{:04}", FIXTURE_KEYS - 1 - i))
                .collect();
            assert_eq!(ids, expected, "descending sorted page correctness");
            for row in &rows {
                match row.get("value") {
                    Some(Bson::Binary(binary)) => {
                        assert_eq!(binary.bytes.len(), PAGINATION_RECORD_BYTES)
                    }
                    other => panic!("sorted row must carry full document value, got {other:?}"),
                }
            }
        },
    );

    // Unbounded sort must still return a first page without falling back to
    // full-set materialization (`INV-006`).
    assert_pagination_rss_bounded_with_ceiling(
        pid,
        FIXTURE_KEYS,
        PAGINATION_RECORD_BYTES,
        ceiling_kib,
        || {
            let find = doc! {
                "find": "pagekv",
                "filter": {},
                "sort": { "_id": -1i32 },
                "batchSize": PAGE_LIMIT as i32,
            };
            let first = mongodb::command(mongo, "demo", find.clone())
                .expect("unbounded sorted first page");
            let batch = first
                .get_document("cursor")
                .expect("cursor")
                .get_array("firstBatch")
                .expect("firstBatch");
            assert_eq!(batch.len(), PAGE_LIMIT, "unbounded sorted first page size");
            let cursor_id = first
                .get_document("cursor")
                .expect("cursor")
                .get_i64("id")
                .expect("cursor id");
            assert_ne!(cursor_id, 0, "unbounded sorted first page keeps a cursor");
            let ids: Vec<String> = batch
                .iter()
                .map(|row| {
                    row.as_document()
                        .expect("row")
                        .get_str("_id")
                        .expect("_id")
                        .to_string()
                })
                .collect();
            let expected: Vec<String> = (0..PAGE_LIMIT)
                .map(|i| format!("k{:04}", FIXTURE_KEYS - 1 - i))
                .collect();
            assert_eq!(ids, expected, "unbounded descending first page order");
        },
    );

    // Unbounded sorted find must page through getMore without retaining the
    // skipped prefix (growing skip) in coordinator RAM (`FR-024`, `INV-006`).
    assert_pagination_rss_bounded_with_ceiling(
        pid,
        FIXTURE_KEYS,
        PAGINATION_RECORD_BYTES,
        ceiling_kib,
        || {
            let find = doc! {
                "find": "pagekv",
                "filter": {},
                "sort": { "_id": 1i32 },
                "batchSize": 5i32,
            };
            let (rows, batch_sizes, cursor_ids) =
                mongodb::find_walk(mongo, "demo", "pagekv", find, 5)
                    .expect("unbounded sorted find full walk");
            assert_eq!(
                batch_sizes,
                vec![5, 5, 5, 5, 5, 5, 5, 5],
                "eight batches of five"
            );
            assert_eq!(cursor_ids.len(), 8, "cursor id per response");
            assert_ne!(cursor_ids[0], 0, "first batch keeps a live cursor");
            assert_eq!(
                *cursor_ids.last().expect("final cursor id"),
                0,
                "walk closes the cursor"
            );
            assert_eq!(rows.len(), FIXTURE_KEYS, "all rows returned");
            let ids: Vec<String> = rows
                .iter()
                .map(|row| row.get_str("_id").expect("_id").to_string())
                .collect();
            let expected: Vec<String> =
                (0..FIXTURE_KEYS).map(|i| format!("k{i:04}")).collect();
            assert_eq!(ids, expected, "ascending sort order across getMore pages");
            for row in &rows {
                match row.get("value") {
                    Some(Bson::Binary(binary)) => {
                        assert_eq!(binary.bytes.len(), PAGINATION_RECORD_BYTES)
                    }
                    other => panic!("sorted paged row must carry full value, got {other:?}"),
                }
            }
        },
    );
}

#[test]
fn mongodb_sorted_skip_find_without_limit_pages() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, mut cluster) = boot_one("");
    let mongo = cluster.mongodb_addr(0);
    const SKIP: i64 = 2;
    const BATCH: i32 = 2;
    const DOC_COUNT: usize = 8;
    cluster.create_committed_container("demo", "skipprobe", "document_store", &[0]);
    mongodb::seed_binary_documents(mongo, "demo", "skipprobe", DOC_COUNT, 32)
        .expect("seed skipprobe documents");

    let assert_sorted_skip_walk = |find: bson::Document, label: &str| {
        let (rows, batch_sizes, cursor_ids) = mongodb::find_walk(
            mongo,
            "demo",
            "skipprobe",
            find,
            BATCH,
        )
        .unwrap_or_else(|error| panic!("{label}: {error}"));
        assert_eq!(
            batch_sizes,
            vec![BATCH as usize, BATCH as usize, BATCH as usize],
            "{label}: batch sizes"
        );
        assert_eq!(cursor_ids.len(), 3, "{label}: cursor id per response");
        assert_ne!(cursor_ids[0], 0, "{label}: first batch keeps a live cursor");
        assert_ne!(cursor_ids[1], 0, "{label}: middle batch keeps a live cursor");
        assert_eq!(
            cursor_ids[2], 0,
            "{label}: walk must close the cursor"
        );
        assert_eq!(
            rows.len(),
            DOC_COUNT - SKIP as usize,
            "{label}: rows after skip"
        );
        let ids: Vec<String> = rows
            .iter()
            .map(|row| row.get_str("_id").expect("_id").to_string())
            .collect();
        let expected: Vec<String> = (SKIP as usize..DOC_COUNT)
            .map(|i| format!("k{i:04}"))
            .collect();
        assert_eq!(ids, expected, "{label}: ascending _id order across getMore pages");
        assert!(
            ids.windows(2).all(|pair| pair[0] < pair[1]),
            "{label}: must not duplicate rows"
        );
        for prefix in 0..SKIP as usize {
            assert!(
                !ids.iter().any(|id| id == &format!("k{prefix:04}")),
                "{label}: skipped prefix k{prefix:04} must not appear"
            );
        }
    };

    assert_sorted_skip_walk(
        doc! {
            "find": "skipprobe",
            "filter": {},
            "sort": { "_id": 1i32 },
            "skip": SKIP,
            "batchSize": BATCH,
        },
        "sorted skip without limit",
    );
    assert_sorted_skip_walk(
        doc! {
            "find": "skipprobe",
            "filter": {},
            "sort": { "_id": 1i32 },
            "skip": SKIP,
            "limit": 0i64,
            "batchSize": BATCH,
        },
        "sorted skip with limit zero",
    );
}

#[test]
fn mongodb_sorted_skip_find_without_limit_bounded_rss() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, mut cluster) = boot_one("");
    let pid = cluster.daemon_pid(0);
    let mongo = cluster.mongodb_addr(0);
    const SKIP: i64 = 10;
    const BATCH: i32 = 5;
    cluster.create_committed_container("demo", "skippage", "document_store", &[0]);
    mongodb::seed_binary_documents(
        mongo,
        "demo",
        "skippage",
        FIXTURE_KEYS,
        PAGINATION_RECORD_BYTES,
    )
    .expect("seed skippage documents");
    let page_kib = PAGE_LIMIT * PAGINATION_RECORD_BYTES / 1024;
    let ceiling_kib = (page_kib * 2 + 512) as u64;

    let assert_sorted_skip_bounded = |find: bson::Document, label: &str| {
        assert_pagination_rss_bounded_with_ceiling(
            pid,
            FIXTURE_KEYS,
            PAGINATION_RECORD_BYTES,
            ceiling_kib,
            || {
                let (rows, batch_sizes, cursor_ids) = mongodb::find_walk(
                    mongo,
                    "demo",
                    "skippage",
                    find,
                    BATCH,
                )
                .unwrap_or_else(|error| panic!("{label}: {error}"));
                assert_eq!(
                    batch_sizes,
                    vec![5, 5, 5, 5, 5, 5],
                    "{label}: batch sizes"
                );
                assert_eq!(cursor_ids.len(), 6, "{label}: cursor id per response");
                assert_ne!(cursor_ids[0], 0, "{label}: first batch keeps a live cursor");
                assert_eq!(
                    *cursor_ids.last().expect("final cursor id"),
                    0,
                    "{label}: walk must close the cursor"
                );
                assert_eq!(
                    rows.len(),
                    FIXTURE_KEYS - SKIP as usize,
                    "{label}: rows after skip"
                );
                let ids: Vec<String> = rows
                    .iter()
                    .map(|row| row.get_str("_id").expect("_id").to_string())
                    .collect();
                let expected: Vec<String> = (SKIP as usize..FIXTURE_KEYS)
                    .map(|i| format!("k{i:04}"))
                    .collect();
                assert_eq!(ids, expected, "{label}: ascending _id order across getMore pages");
                assert!(
                    ids.windows(2).all(|pair| pair[0] < pair[1]),
                    "{label}: must not duplicate rows"
                );
                for prefix in 0..SKIP as usize {
                    assert!(
                        !ids.iter().any(|id| id == &format!("k{prefix:04}")),
                        "{label}: skipped prefix k{prefix:04} must not appear"
                    );
                }
                for row in &rows {
                    match row.get("value") {
                        Some(Bson::Binary(binary)) => {
                            assert_eq!(binary.bytes.len(), PAGINATION_RECORD_BYTES)
                        }
                        other => panic!("{label}: expected binary value, got {other:?}"),
                    }
                }
            },
        );
    };

    assert_sorted_skip_bounded(
        doc! {
            "find": "skippage",
            "filter": {},
            "sort": { "_id": 1i32 },
            "skip": SKIP,
            "batchSize": BATCH,
        },
        "sorted skip without limit",
    );
    assert_sorted_skip_bounded(
        doc! {
            "find": "skippage",
            "filter": {},
            "sort": { "_id": 1i32 },
            "skip": SKIP,
            "limit": 0i64,
            "batchSize": BATCH,
        },
        "sorted skip with limit zero",
    );
}

#[test]
fn mongodb_unbounded_find_first_page_respects_max_result() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let snippet = "limits {\n  max_result 4KiB;\n}\n";
    let (_root, mut cluster) = boot_one(snippet);
    let mongo = cluster.mongodb_addr(0);
    const DOC_COUNT: usize = 8;
    const DOC_BYTES: usize = 1024;
    const BATCH: i32 = 2;
    cluster.create_committed_container("demo", "mrkv", "document_store", &[0]);
    mongodb::seed_binary_documents(mongo, "demo", "mrkv", DOC_COUNT, DOC_BYTES)
        .expect("seed mongodb documents");

    let find = doc! {
        "find": "mrkv",
        "filter": {},
        "batchSize": BATCH,
    };
    let first = mongodb::command(mongo, "demo", find).expect("unbounded find first page");
    assert_eq!(first.get_f64("ok").unwrap_or(0.0), 1.0, "first page reply: {first:?}");
    let cursor = first.get_document("cursor").expect("cursor");
    let batch = cursor.get_array("firstBatch").expect("firstBatch");
    assert_eq!(
        batch.len(),
        BATCH as usize,
        "first batch must honor batchSize"
    );
    let cursor_id = cursor.get_i64("id").expect("cursor id");
    assert_ne!(cursor_id, 0, "matching set exceeds first batch — cursor must be live");

    let find_with_limit = doc! {
        "find": "mrkv",
        "filter": {},
        "limit": BATCH as i64,
        "batchSize": BATCH,
    };
    let limited = mongodb::command(mongo, "demo", find_with_limit).expect("limited find");
    assert_eq!(
        limited.get_f64("ok").unwrap_or(0.0),
        1.0,
        "limited find reply: {limited:?}"
    );
    let limited_batch = limited
        .get_document("cursor")
        .expect("limited cursor")
        .get_array("firstBatch")
        .expect("limited firstBatch");
    assert_eq!(
        limited_batch.len(),
        BATCH as usize,
        "explicit limit must still return a full first batch"
    );
}

#[test]
fn mongodb_getmore_respects_max_result() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let snippet = "limits {\n  max_result 4KiB;\n}\n";
    let (_root, mut cluster) = boot_one(snippet);
    let mongo = cluster.mongodb_addr(0);
    const DOC_COUNT: usize = 8;
    const DOC_BYTES: usize = 1024;
    const FIRST_BATCH: i32 = 2;
    const OVERSIZE_BATCH: i32 = 8;

    let assert_getmore_refused = |collection: &str, find: bson::Document| {
        let (first, more) = mongodb::find_then_getmore(
            mongo,
            "demo",
            find,
            collection,
            OVERSIZE_BATCH,
        )
        .expect("find + getMore on one connection");
        assert_eq!(
            first.get_f64("ok").unwrap_or(0.0),
            1.0,
            "first page reply: {first:?}"
        );
        let cursor = first.get_document("cursor").expect("cursor");
        assert_eq!(
            cursor
                .get_array("firstBatch")
                .expect("firstBatch")
                .len(),
            FIRST_BATCH as usize,
            "first batch must honor batchSize"
        );
        let cursor_id = cursor.get_i64("id").expect("cursor id");
        assert_ne!(cursor_id, 0, "first page must leave a live cursor");
        assert_eq!(
            more.get_f64("ok").unwrap_or(0.0),
            0.0,
            "oversize getMore must refuse: {more:?}"
        );
        assert_eq!(
            more.get_i32("code").expect("code"),
            10335,
            "getMore refusal: {more:?}"
        );
        assert!(
            more
                .get_str("errmsg")
                .expect("errmsg")
                .contains("limit_exceeded:result"),
            "getMore refusal: {more:?}"
        );
        assert!(
            more.get("cursor").is_none(),
            "oversize getMore must not return a truncated batch: {more:?}"
        );
    };

    cluster.create_committed_container("demo", "gmr", "document_store", &[0]);
    mongodb::seed_binary_documents(mongo, "demo", "gmr", DOC_COUNT, DOC_BYTES)
        .expect("seed document_store collection");

    assert_getmore_refused(
        "gmr",
        doc! {
            "find": "gmr",
            "filter": {},
            "batchSize": FIRST_BATCH,
        },
    );
    assert_getmore_refused(
        "gmr",
        doc! {
            "find": "gmr",
            "filter": {},
            "sort": { "_id": 1i32 },
            "batchSize": FIRST_BATCH,
        },
    );

    cluster.create_committed_container("demo", "gmskip", "document_store", &[0]);
    mongodb::seed_binary_documents(mongo, "demo", "gmskip", DOC_COUNT, DOC_BYTES)
        .expect("seed gmskip documents");
    assert_getmore_refused(
        "gmskip",
        doc! {
            "find": "gmskip",
            "filter": {},
            "sort": { "_id": 1i32 },
            "skip": 2i64,
            "batchSize": FIRST_BATCH,
        },
    );

    cluster.create_committed_container("demo", "gmkv", "kv", &[0]);
    mongodb::seed_binary_documents(mongo, "demo", "gmkv", DOC_COUNT, DOC_BYTES)
        .expect("seed kv collection");
    assert_getmore_refused(
        "gmkv",
        doc! {
            "find": "gmkv",
            "filter": {},
            "batchSize": FIRST_BATCH,
        },
    );
}

#[test]
fn cassandra_paging_bounded() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("");
    let pid = cluster.daemon_pid(0);
    let addr = cluster.cassandra_addr(0);
    let mut client = CqlClient::connect(addr).expect("cassandra connect");
    client
        .query(
            "CREATE KEYSPACE IF NOT EXISTS limits WITH replication = {'class':'SimpleStrategy','replication_factor':1}",
            1,
        )
        .expect("create keyspace");
    client
        .query(
            "CREATE TABLE IF NOT EXISTS limits.items (id int PRIMARY KEY, v text)",
            1,
        )
        .expect("create table");
    let blob = String::from_utf8(pagination_blob()).expect("pagination blob utf8");
    for i in 0..FIXTURE_KEYS {
        client
            .query(
                &format!("INSERT INTO limits.items (id, v) VALUES ({i}, '{blob}')"),
                1,
            )
            .expect("insert row");
    }
    let warmup_page = client
        .query_paged(
            "SELECT id, v FROM limits.items",
            1,
            Some(PAGE_LIMIT as i32),
            None,
        )
        .expect("warmup paged select");
    assert_eq!(warmup_page.rows.len(), PAGE_LIMIT);
    settle_cassandra_fixture_rss_after_bounded_read(pid);
    assert_pagination_rss_bounded(pid, FIXTURE_KEYS, PAGINATION_RECORD_BYTES, || {
        let page = client
            .query_paged(
                "SELECT id, v FROM limits.items",
                1,
                Some(PAGE_LIMIT as i32),
                None,
            )
            .expect("paged select");
        assert_eq!(page.rows.len(), PAGE_LIMIT, "first cql page");
        assert!(
            page.paging_state.is_some(),
            "truncated page must carry paging state"
        );
    });

    // Walk to the last page outside the RSS window, then measure that page.
    // An implementation that re-materializes the skipped prefix holds every
    // earlier 128 KiB row on the final page.
    let mut state = {
        let first = client
            .query_paged(
                "SELECT id, v FROM limits.items",
                1,
                Some(PAGE_LIMIT as i32),
                None,
            )
            .expect("paged select");
        first.paging_state.expect("first page state")
    };
    let mut pages = 1usize;
    loop {
        let page = client
            .query_paged(
                "SELECT id, v FROM limits.items",
                1,
                Some(PAGE_LIMIT as i32),
                Some(state.as_slice()),
            )
            .expect("continuation page");
        pages += 1;
        match page.paging_state {
            Some(next) => {
                assert!(pages < 8, "cassandra paging did not terminate");
                state = next;
            }
            None => break,
        }
    }
    assert!(pages >= 3, "fixture must span more than two pages: {pages}");
    // Re-read the penultimate token by walking again, then bound the last page.
    let mut token = client
        .query_paged(
            "SELECT id, v FROM limits.items",
            1,
            Some(PAGE_LIMIT as i32),
            None,
        )
        .expect("restart paging")
        .paging_state
        .expect("restart state");
    for _ in 1..pages - 1 {
        let page = client
            .query_paged(
                "SELECT id, v FROM limits.items",
                1,
                Some(PAGE_LIMIT as i32),
                Some(token.as_slice()),
            )
            .expect("advance paging");
        token = page.paging_state.expect("intermediate paging state");
    }
    assert_pagination_rss_bounded(pid, FIXTURE_KEYS, PAGINATION_RECORD_BYTES, || {
        let last = client
            .query_paged(
                "SELECT id, v FROM limits.items",
                1,
                Some(PAGE_LIMIT as i32),
                Some(token.as_slice()),
            )
            .expect("last cql page");
        assert_eq!(last.rows.len(), PAGE_LIMIT, "last cql page");
        assert!(
            last.paging_state.is_none(),
            "final cassandra page must not carry paging state"
        );
    });
}

#[test]
fn cassandra_select_limit_does_not_materialize_table() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("");
    let pid = cluster.daemon_pid(0);
    let addr = cluster.cassandra_addr(0);
    let mut client = CqlClient::connect(addr).expect("cassandra connect");
    client
        .query(
            "CREATE KEYSPACE IF NOT EXISTS limits WITH replication = {'class':'SimpleStrategy','replication_factor':1}",
            1,
        )
        .expect("create keyspace");
    client
        .query(
            "CREATE TABLE IF NOT EXISTS limits.limit_rows (id int PRIMARY KEY, v text)",
            1,
        )
        .expect("create table");
    let blob = String::from_utf8(pagination_blob()).expect("pagination blob utf8");
    for i in 0..FIXTURE_KEYS {
        client
            .query(
                &format!("INSERT INTO limits.limit_rows (id, v) VALUES ({i}, '{blob}')"),
                1,
            )
            .expect("insert row");
    }
    let warmup = client
        .query(
            &format!("SELECT id, v FROM limits.limit_rows LIMIT {PAGE_LIMIT}"),
            1,
        )
        .expect("warmup select with limit");
    assert_eq!(warmup.rows.len(), PAGE_LIMIT);
    settle_cassandra_fixture_rss_after_bounded_read(pid);
    const SELECT_LIMIT_REPEATS: usize = 8;
    for repeat in 0..SELECT_LIMIT_REPEATS {
        assert_pagination_rss_bounded(pid, FIXTURE_KEYS, PAGINATION_RECORD_BYTES, || {
            let result = client
                .query(
                    &format!("SELECT id, v FROM limits.limit_rows LIMIT {PAGE_LIMIT}"),
                    1,
                )
                .expect("select with limit only");
            assert_eq!(
                result.rows.len(),
                PAGE_LIMIT,
                "LIMIT must return exactly {PAGE_LIMIT} rows without protocol paging \
                 (repeat {repeat})"
            );
            assert!(
                result.paging_state.is_none(),
                "LIMIT without Page_size must not emit paging state (repeat {repeat})"
            );
        });
    }
}

#[test]
fn cassandra_select_limit_bounded_after_restart() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, mut cluster) = boot_one("");
    let addr = cluster.cassandra_addr(0);
    let mut client = CqlClient::connect(addr).expect("cassandra connect");
    client
        .query(
            "CREATE KEYSPACE IF NOT EXISTS limits WITH replication = {'class':'SimpleStrategy','replication_factor':1}",
            1,
        )
        .expect("create keyspace");
    client
        .query(
            "CREATE TABLE IF NOT EXISTS limits.restart_rows (id int PRIMARY KEY, v text)",
            1,
        )
        .expect("create table");
    let blob = String::from_utf8(pagination_blob()).expect("pagination blob utf8");
    for i in 0..FIXTURE_KEYS {
        client
            .query(
                &format!("INSERT INTO limits.restart_rows (id, v) VALUES ({i}, '{blob}')"),
                1,
            )
            .expect("insert row");
    }
    fn tree_has_extension(root: &std::path::Path, ext: &str) -> bool {
        let Ok(read) = std::fs::read_dir(root) else {
            return false;
        };
        for entry in read.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if tree_has_extension(&path, ext) {
                    return true;
                }
            } else if path.extension().and_then(|x| x.to_str()) == Some(ext) {
                return true;
            }
        }
        false
    }
    assert!(
        tree_has_extension(&cluster.data_dir(0), "sst"),
        "fixture must flush to on-disk SSTables before restart"
    );
    let admin = cluster.admin(0);
    let flush_body = serde_json::json!({
        "keyspace": "limits",
        "table": "restart_rows",
    })
    .to_string();
    let flush = admin.post_with_bearer(
        "/v1/cassandra/flush",
        cluster.admin_token(),
        flush_body.as_bytes(),
    );
    assert_eq!(
        flush.status,
        200,
        "cassandra flush before restart: {}",
        flush.text()
    );
    assert_eq!(
        flush.json().get("flushed").and_then(|v| v.as_bool()),
        Some(true),
        "memtable must be on disk before restart RSS probe"
    );
    cluster.restart(0);
    cluster.wait_ready(0);
    let pid = cluster.daemon_pid(0);
    let mut client = CqlClient::connect(addr).expect("cassandra reconnect after restart");

    const SELECT_LIMIT_REPEATS: usize = 3;
    for repeat in 0..SELECT_LIMIT_REPEATS {
        assert_pagination_rss_bounded(pid, FIXTURE_KEYS, PAGINATION_RECORD_BYTES, || {
            let result = client
                .query(
                    &format!("SELECT id, v FROM limits.restart_rows LIMIT {PAGE_LIMIT}"),
                    1,
                )
                .expect("select with limit after SSTable reopen");
            assert_eq!(
                result.rows.len(),
                PAGE_LIMIT,
                "LIMIT must return exactly {PAGE_LIMIT} rows without protocol paging \
                 after restart (repeat {repeat})"
            );
            assert!(
                result.paging_state.is_none(),
                "LIMIT without Page_size must not emit paging state after restart (repeat {repeat})"
            );
        });
        if repeat == 0 {
            settle_cassandra_fixture_rss_after_bounded_read(pid);
        }
    }
    let point = client
        .query(
            &format!(
                "SELECT id, v FROM limits.restart_rows WHERE id = {} LIMIT 1",
                FIXTURE_KEYS - 1
            ),
            1,
        )
        .expect("point read after restart");
    assert_eq!(point.rows.len(), 1, "point read must return flushed row");
    assert_eq!(
        point.rows[0].len(),
        2,
        "point read must project committed columns"
    );
}

#[test]
fn cassandra_unflushed_overwrite_survives_restart() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, mut cluster) = boot_one("");
    let addr = cluster.cassandra_addr(0);
    let mut client = CqlClient::connect(addr).expect("cassandra connect");
    client
        .query(
            "CREATE KEYSPACE IF NOT EXISTS limits WITH replication = {'class':'SimpleStrategy','replication_factor':1}",
            1,
        )
        .expect("create keyspace");
    client
        .query(
            "CREATE TABLE IF NOT EXISTS limits.unflushed_overwrite (id int PRIMARY KEY, v text)",
            1,
        )
        .expect("create table");
    client
        .query(
            "INSERT INTO limits.unflushed_overwrite (id, v) VALUES (1, 'old-value')",
            1,
        )
        .expect("insert old value");
    let admin = cluster.admin(0);
    let flush_body = serde_json::json!({
        "keyspace": "limits",
        "table": "unflushed_overwrite",
    })
    .to_string();
    let flush = admin.post_with_bearer(
        "/v1/cassandra/flush",
        cluster.admin_token(),
        flush_body.as_bytes(),
    );
    assert_eq!(flush.status, 200, "flush before overwrite: {}", flush.text());
    client
        .query(
            "INSERT INTO limits.unflushed_overwrite (id, v) VALUES (1, 'new-value')",
            1,
        )
        .expect("overwrite without flush");
    client
        .query(
            "INSERT INTO limits.unflushed_overwrite (id, v) VALUES (2, 'brand-new')",
            1,
        )
        .expect("second row without flush");
    let before = client
        .query(
            "SELECT id, v FROM limits.unflushed_overwrite WHERE id = 1",
            1,
        )
        .expect("read before restart");
    assert_eq!(before.rows.len(), 1);
    assert_eq!(before.rows[0][1].as_deref(), Some("new-value"));
    cluster.restart(0);
    cluster.wait_ready(0);
    let mut client = CqlClient::connect(addr).expect("reconnect after restart");
    let after_one = client
        .query(
            "SELECT id, v FROM limits.unflushed_overwrite WHERE id = 1",
            1,
        )
        .expect("read id=1 after restart");
    assert_eq!(after_one.rows.len(), 1);
    assert_eq!(
        after_one.rows[0][1].as_deref(),
        Some("new-value"),
        "acknowledged overwrite must survive restart without a second flush"
    );
    let after_two = client
        .query(
            "SELECT id, v FROM limits.unflushed_overwrite WHERE id = 2",
            1,
        )
        .expect("read id=2 after restart");
    assert_eq!(after_two.rows.len(), 1);
    assert_eq!(after_two.rows[0][1].as_deref(), Some("brand-new"));
}

#[test]
fn cassandra_partial_update_keeps_flushed_columns_after_restart() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, mut cluster) = boot_one("");
    let addr = cluster.cassandra_addr(0);
    let mut client = CqlClient::connect(addr).expect("cassandra connect");
    client
        .query(
            "CREATE KEYSPACE IF NOT EXISTS limits WITH replication = {'class':'SimpleStrategy','replication_factor':1}",
            1,
        )
        .expect("create keyspace");
    client
        .query(
            "CREATE TABLE IF NOT EXISTS limits.partial_update_rows (id int PRIMARY KEY, a text, b text)",
            1,
        )
        .expect("create table");
    client
        .query(
            "INSERT INTO limits.partial_update_rows (id, a, b) VALUES (1, 'a-old', 'b-keep')",
            1,
        )
        .expect("insert both columns");
    let admin = cluster.admin(0);
    let flush_body = serde_json::json!({
        "keyspace": "limits",
        "table": "partial_update_rows",
    })
    .to_string();
    let flush = admin.post_with_bearer(
        "/v1/cassandra/flush",
        cluster.admin_token(),
        flush_body.as_bytes(),
    );
    assert_eq!(flush.status, 200, "flush before partial update: {}", flush.text());
    client
        .query(
            "UPDATE limits.partial_update_rows SET a = 'a-new' WHERE id = 1",
            1,
        )
        .expect("partial column update");
    let before = client
        .query(
            "SELECT id, a, b FROM limits.partial_update_rows WHERE id = 1",
            1,
        )
        .expect("read before restart");
    assert_eq!(before.rows.len(), 1);
    assert_eq!(before.rows[0].len(), 3);
    assert_eq!(before.rows[0][1].as_deref(), Some("a-new"));
    assert_eq!(
        before.rows[0][2].as_deref(),
        Some("b-keep"),
        "flushed untouched column must survive partial memtable update before restart"
    );
    cluster.restart(0);
    cluster.wait_ready(0);
    let mut client = CqlClient::connect(addr).expect("reconnect after restart");
    let after = client
        .query(
            "SELECT id, a, b FROM limits.partial_update_rows WHERE id = 1",
            1,
        )
        .expect("read after restart");
    assert_eq!(after.rows.len(), 1);
    assert_eq!(after.rows[0].len(), 3);
    assert_eq!(after.rows[0][1].as_deref(), Some("a-new"));
    assert_eq!(
        after.rows[0][2].as_deref(),
        Some("b-keep"),
        "flushed untouched column must survive partial memtable update after restart"
    );
}

#[test]
fn cassandra_partial_insert_keeps_flushed_columns_after_restart() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, mut cluster) = boot_one("");
    let addr = cluster.cassandra_addr(0);
    let mut client = CqlClient::connect(addr).expect("cassandra connect");
    client
        .query(
            "CREATE KEYSPACE IF NOT EXISTS limits WITH replication = {'class':'SimpleStrategy','replication_factor':1}",
            1,
        )
        .expect("create keyspace");
    client
        .query(
            "CREATE TABLE IF NOT EXISTS limits.partial_insert_rows (id int PRIMARY KEY, a text, b text)",
            1,
        )
        .expect("create table");
    client
        .query(
            "INSERT INTO limits.partial_insert_rows (id, a, b) VALUES (2, 'a2', 'b2')",
            1,
        )
        .expect("insert both columns");
    let admin = cluster.admin(0);
    let flush_body = serde_json::json!({
        "keyspace": "limits",
        "table": "partial_insert_rows",
    })
    .to_string();
    let flush = admin.post_with_bearer(
        "/v1/cassandra/flush",
        cluster.admin_token(),
        flush_body.as_bytes(),
    );
    assert_eq!(flush.status, 200, "flush before partial insert: {}", flush.text());
    client
        .query(
            "INSERT INTO limits.partial_insert_rows (id, a) VALUES (2, 'a2-new')",
            1,
        )
        .expect("partial column insert");
    let before = client
        .query(
            "SELECT id, a, b FROM limits.partial_insert_rows WHERE id = 2",
            1,
        )
        .expect("read before restart");
    assert_eq!(before.rows.len(), 1);
    assert_eq!(before.rows[0].len(), 3);
    assert_eq!(before.rows[0][1].as_deref(), Some("a2-new"));
    assert_eq!(
        before.rows[0][2].as_deref(),
        Some("b2"),
        "flushed untouched column must survive partial memtable insert before restart"
    );
    cluster.restart(0);
    cluster.wait_ready(0);
    let mut client = CqlClient::connect(addr).expect("reconnect after restart");
    let after = client
        .query(
            "SELECT id, a, b FROM limits.partial_insert_rows WHERE id = 2",
            1,
        )
        .expect("read after restart");
    assert_eq!(after.rows.len(), 1);
    assert_eq!(after.rows[0].len(), 3);
    assert_eq!(after.rows[0][1].as_deref(), Some("a2-new"));
    assert_eq!(
        after.rows[0][2].as_deref(),
        Some("b2"),
        "flushed untouched column must survive partial memtable insert after restart"
    );
}

/// Listing materializes key names and object metadata, not object bodies.
const S3_LIST_KEY_BYTES: usize = 900;
const S3_LIST_KEYS: usize = 6000;
const S3_SMALL_KEYS: usize = 12;

fn xml_tag_values(body: &str, tag: &str) -> Vec<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut out = Vec::new();
    let mut rest = body;
    while let Some(start) = rest.find(&open) {
        rest = &rest[start + open.len()..];
        let Some(end) = rest.find(&close) else {
            break;
        };
        out.push(rest[..end].to_string());
        rest = &rest[end + close.len()..];
    }
    out
}

fn xml_first_tag_value(body: &str, tag: &str) -> Option<String> {
    xml_tag_values(body, tag).into_iter().next()
}

/// `031` FR-024 / INV-006 / SC-014: S3 LIST returns the exact first page
/// (sorted, bounded RSS), carries a continuation token, resumes without gaps or
/// duplicates, and terminates with `IsTruncated=false` and no token on the
/// final page.
#[test]
fn s3_list_first_page_bounded() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("");
    let pid = cluster.daemon_pid(0);
    let addr = cluster.s3_addr(0);
    let pad = "k".repeat(S3_LIST_KEY_BYTES.saturating_sub(16));
    let key_for = |i: usize| format!("page/{i:05}-{pad}");
    for i in 0..S3_LIST_KEYS {
        let key = key_for(i);
        let resp = s3::put_object(addr, "demo", &key, b"x", "ONE").expect("put object");
        assert_eq!(
            resp.status,
            200,
            "put {}",
            String::from_utf8_lossy(resp.body())
        );
    }
    for i in 0..S3_SMALL_KEYS {
        let key = format!("tail/{i:02}-{pad}");
        let resp = s3::put_object(addr, "demo", &key, b"x", "ONE").expect("put object");
        assert_eq!(
            resp.status,
            200,
            "put {}",
            String::from_utf8_lossy(resp.body())
        );
    }

    let expected_first: Vec<String> = (0..PAGE_LIMIT).map(key_for).collect();
    let expected_second: Vec<String> = (PAGE_LIMIT..PAGE_LIMIT * 2).map(key_for).collect();
    let mut first_token: Option<String> = None;
    assert_pagination_rss_bounded(pid, S3_LIST_KEYS, S3_LIST_KEY_BYTES, || {
        let resp = s3::list_objects_v2(addr, "demo", "page/", PAGE_LIMIT, None).expect("list");
        assert_eq!(resp.status, 200, "{}", String::from_utf8_lossy(resp.body()));
        let body = String::from_utf8_lossy(resp.body());
        let keys = xml_tag_values(&body, "Key");
        assert_eq!(
            keys, expected_first,
            "first page must be the sorted first {PAGE_LIMIT} keys: {body}"
        );
        assert!(
            body.contains("<IsTruncated>true</IsTruncated>"),
            "fixture larger than one page: {body}"
        );
        let token = xml_first_tag_value(&body, "NextContinuationToken")
            .unwrap_or_else(|| panic!("truncated page must carry continuation token: {body}"));
        assert!(
            !token.is_empty(),
            "continuation token must not be empty: {body}"
        );
        first_token = Some(token);
    });

    let token = first_token.expect("first page captured continuation token");
    let second = s3::list_objects_v2(
        addr,
        "demo",
        "page/",
        PAGE_LIMIT,
        Some(token.as_str()),
    )
    .expect("second list page");
    assert_eq!(
        second.status,
        200,
        "{}",
        String::from_utf8_lossy(second.body())
    );
    let second_body = String::from_utf8_lossy(second.body());
    let second_keys = xml_tag_values(&second_body, "Key");
    assert_eq!(
        second_keys, expected_second,
        "continuation page must resume immediately after the first page with no gaps or duplicates: {second_body}"
    );
    assert!(
        second_keys.iter().all(|k| !expected_first.contains(k)),
        "continuation page must not repeat first-page keys: {second_body}"
    );
    assert!(
        second_keys.windows(2).all(|w| w[0] < w[1]),
        "continuation page must stay sorted: {second_body}"
    );
    assert!(
        second_body.contains("<IsTruncated>true</IsTruncated>"),
        "second page is still not the last: {second_body}"
    );
    let second_token = xml_first_tag_value(&second_body, "NextContinuationToken")
        .expect("second page continuation token");
    assert_ne!(
        second_token, token,
        "continuation cursor must advance between pages"
    );

    // Walk the small prefix to the final page to prove termination semantics.
    let tail_first = s3::list_objects_v2(addr, "demo", "tail/", PAGE_LIMIT, None)
        .expect("tail first page");
    assert_eq!(
        tail_first.status,
        200,
        "{}",
        String::from_utf8_lossy(tail_first.body())
    );
    let tail_first_body = String::from_utf8_lossy(tail_first.body());
    let tail_first_keys = xml_tag_values(&tail_first_body, "Key");
    assert_eq!(tail_first_keys.len(), PAGE_LIMIT, "{tail_first_body}");
    assert!(
        tail_first_body.contains("<IsTruncated>true</IsTruncated>"),
        "{tail_first_body}"
    );
    let tail_token = xml_first_tag_value(&tail_first_body, "NextContinuationToken")
        .expect("tail first page token");
    let tail_second = s3::list_objects_v2(
        addr,
        "demo",
        "tail/",
        PAGE_LIMIT,
        Some(tail_token.as_str()),
    )
    .expect("tail second page");
    assert_eq!(
        tail_second.status,
        200,
        "{}",
        String::from_utf8_lossy(tail_second.body())
    );
    let tail_second_body = String::from_utf8_lossy(tail_second.body());
    let tail_second_keys = xml_tag_values(&tail_second_body, "Key");
    assert_eq!(
        tail_second_keys.len(),
        S3_SMALL_KEYS - PAGE_LIMIT,
        "final page must contain the remaining keys: {tail_second_body}"
    );
    assert!(
        tail_second_keys.iter().all(|k| !tail_first_keys.contains(k)),
        "final page must not repeat first-page keys: {tail_second_body}"
    );
    assert!(
        tail_second_body.contains("<IsTruncated>false</IsTruncated>"),
        "final page must not be truncated: {tail_second_body}"
    );
    assert!(
        !tail_second_body.contains("NextContinuationToken"),
        "final page must not advertise a continuation token: {tail_second_body}"
    );
}

/// `031` FR-027: `DeleteBucket` emptiness must not clone the full user-key set.
#[test]
fn s3_delete_bucket_nonempty_check_is_pagination_honest() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("");
    let pid = cluster.daemon_pid(0);
    let addr = cluster.s3_addr(0);
    let created = s3::create_bucket(addr, "delprobe", "ONE").expect("create bucket");
    assert_eq!(
        created.status,
        200,
        "{}",
        String::from_utf8_lossy(created.body())
    );
    let pad = "k".repeat(S3_LIST_KEY_BYTES.saturating_sub(16));
    for i in 0..S3_LIST_KEYS {
        let key = format!("obj/{i:05}-{pad}");
        let resp = s3::put_object(addr, "delprobe", &key, b"x", "ONE").expect("put");
        assert_eq!(resp.status, 200, "{}", String::from_utf8_lossy(resp.body()));
    }
    assert_pagination_rss_bounded(pid, S3_LIST_KEYS, S3_LIST_KEY_BYTES, || {
        let resp = s3::delete_bucket(addr, "delprobe", "ONE").expect("delete bucket");
        assert_eq!(
            resp.status,
            409,
            "non-empty bucket delete must refuse: {}",
            String::from_utf8_lossy(resp.body())
        );
        let body = String::from_utf8_lossy(resp.body());
        assert!(
            body.contains("BucketNotEmpty"),
            "expected BucketNotEmpty: {body}"
        );
    });
}

/// `031` FR-027: WebDAV `COPY` of a large collection must not retain every
/// member key in coordinator RAM across catalog pages.
#[test]
fn webdav_copy_collection_own_members_are_pagination_honest() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("");
    let pid = cluster.daemon_pid(0);
    let s3_addr = cluster.s3_addr(0);
    let webdav_addr = cluster.webdav_addr(0);
    let pad = "k".repeat(S3_LIST_KEY_BYTES.saturating_sub(16));
    for i in 0..S3_LIST_KEYS {
        let key = format!("walk/{i:05}-{pad}");
        let resp = s3::put_object(s3_addr, "demo", &key, b"x", "ONE").expect("walk member");
        assert_eq!(resp.status, 200, "{}", String::from_utf8_lossy(resp.body()));
        let dst = format!("walk-copy/{i:05}-{pad}");
        let dst_resp = s3::put_object(s3_addr, "demo", &dst, b"y", "ONE").expect("dest exists");
        assert_eq!(dst_resp.status, 200, "{}", String::from_utf8_lossy(dst_resp.body()));
    }

    assert_pagination_rss_bounded(pid, S3_LIST_KEYS, S3_LIST_KEY_BYTES, || {
        let head = format!(
            "COPY /demo/walk HTTP/1.1\r\n\
             Host: 127.0.0.1\r\n\
             Authorization: Basic ZGVtbzpkZW1v\r\n\
             Destination: http://127.0.0.1/demo/walk-copy\r\n\
             Depth: infinity\r\n\
             Overwrite: F\r\n\
             X-SpaceStorage-Quorum: ONE\r\n\
             Content-Length: 0\r\n\
             Connection: close\r\n\r\n"
        );
        let resp = s3::http_roundtrip(webdav_addr, &head, b"").expect("copy collection");
        assert_eq!(
            resp.status, 412,
            "COPY with Overwrite: F must refuse when destinations exist: {} {}",
            resp.status,
            String::from_utf8_lossy(resp.body())
        );
    });
}

/// `031` FR-027: WebDAV `COPY` collection walks must page under the source
/// prefix and must not materialize unrelated keys in the same container.
#[test]
fn webdav_copy_collection_walk_is_pagination_honest() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("");
    let pid = cluster.daemon_pid(0);
    let s3_addr = cluster.s3_addr(0);
    let webdav_addr = cluster.webdav_addr(0);
    let pad = "k".repeat(S3_LIST_KEY_BYTES.saturating_sub(16));
    for i in 0..S3_LIST_KEYS {
        let key = format!("bulk/{i:05}-{pad}");
        let resp = s3::put_object(s3_addr, "demo", &key, b"x", "ONE").expect("bulk put");
        assert_eq!(resp.status, 200, "{}", String::from_utf8_lossy(resp.body()));
    }
    let member = format!("walk/only-{pad}");
    let resp = s3::put_object(s3_addr, "demo", &member, b"x", "ONE").expect("walk member");
    assert_eq!(resp.status, 200, "{}", String::from_utf8_lossy(resp.body()));

    assert_pagination_rss_bounded(pid, S3_LIST_KEYS, S3_LIST_KEY_BYTES, || {
        let head = format!(
            "COPY /demo/walk HTTP/1.1\r\n\
             Host: 127.0.0.1\r\n\
             Authorization: Basic ZGVtbzpkZW1v\r\n\
             Destination: http://127.0.0.1/demo/walk-copy\r\n\
             Depth: infinity\r\n\
             Overwrite: T\r\n\
             X-SpaceStorage-Quorum: ONE\r\n\
             Content-Length: 0\r\n\
             Connection: close\r\n\r\n"
        );
        let resp = s3::http_roundtrip(webdav_addr, &head, b"").expect("copy collection");
        assert!(
            resp.status == 201 || resp.status == 204 || resp.status == 207,
            "COPY collection must succeed: {} {}",
            resp.status,
            String::from_utf8_lossy(resp.body())
        );
    });
}

/// `031` FR-027: WebDAV lock discovery must page the lock-store container.
#[test]
fn webdav_lock_listing_is_pagination_honest() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("");
    let pid = cluster.daemon_pid(0);
    let webdav_addr = cluster.webdav_addr(0);
    let pad = "k".repeat(S3_LIST_KEY_BYTES.saturating_sub(16));
    let lockinfo = br#"<D:lockinfo xmlns:D="DAV:"><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype><D:owner>limits-test</D:owner></D:lockinfo>"#;
    let lock_bootstrap = format!(
        "LOCK /demo/bootstrap HTTP/1.1\r\n\
         Host: 127.0.0.1\r\n\
         Authorization: Basic ZGVtbzpkZW1v\r\n\
         Depth: 0\r\n\
         Timeout: Second-3600\r\n\
         X-SpaceStorage-Quorum: ONE\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        lockinfo.len()
    );
    let boot = s3::http_roundtrip(webdav_addr, &lock_bootstrap, lockinfo).expect("bootstrap lock store");
    assert!(
        boot.status == 200 || boot.status == 201,
        "lock store bootstrap: {} {}",
        boot.status,
        String::from_utf8_lossy(boot.body())
    );
    for i in 0..S3_LIST_KEYS {
        let target = format!("/demo/lock-{i:05}-{pad}");
        let lockinfo = br#"<D:lockinfo xmlns:D="DAV:"><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype><D:owner>limits-test</D:owner></D:lockinfo>"#;
        let lock_head = format!(
            "LOCK {target} HTTP/1.1\r\n\
             Host: 127.0.0.1\r\n\
             Authorization: Basic ZGVtbzpkZW1v\r\n\
             Depth: 0\r\n\
             Timeout: Second-3600\r\n\
             X-SpaceStorage-Quorum: ONE\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n",
            lockinfo.len()
        );
        let resp = s3::http_roundtrip(webdav_addr, &lock_head, lockinfo).expect("seed lock");
        assert!(
            resp.status == 200 || resp.status == 201,
            "LOCK seed: {} {}",
            resp.status,
            String::from_utf8_lossy(resp.body())
        );
    }

    assert_pagination_rss_bounded(pid, S3_LIST_KEYS, S3_LIST_KEY_BYTES, || {
        let head = format!(
            "PROPFIND /demo/bootstrap HTTP/1.1\r\n\
             Host: 127.0.0.1\r\n\
             Authorization: Basic ZGVtbzpkZW1v\r\n\
             Depth: 0\r\n\
             Content-Length: 0\r\n\
             Connection: close\r\n\r\n"
        );
        let resp = s3::http_roundtrip(webdav_addr, &head, b"").expect("propfind lockdiscovery");
        assert_eq!(
            resp.status,
            207,
            "PROPFIND depth 0: {} {}",
            resp.status,
            String::from_utf8_lossy(resp.body())
        );
        let body = String::from_utf8_lossy(resp.body());
        assert!(
            body.contains("<D:lockdiscovery>"),
            "bootstrap resource must still expose lockdiscovery: {body}"
        );
    });
}

/// `031` FR-026/FR-027: hidden `.webdav_locks` must not surface on client S3/WebDAV routes.
#[test]
fn hidden_webdav_locks_container_not_client_visible() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("");
    let s3_addr = cluster.s3_addr(0);
    let webdav_addr = cluster.webdav_addr(0);
    let lockinfo = br#"<D:lockinfo xmlns:D="DAV:"><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype><D:owner>hidden-test</D:owner></D:lockinfo>"#;
    let lock_head = format!(
        "LOCK /demo/hidden-probe HTTP/1.1\r\n\
         Host: 127.0.0.1\r\n\
         Authorization: Basic ZGVtbzpkZW1v\r\n\
         Depth: 0\r\n\
         Timeout: Second-3600\r\n\
         X-SpaceStorage-Quorum: ONE\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        lockinfo.len()
    );
    let lock = s3::http_roundtrip(webdav_addr, &lock_head, lockinfo).expect("lock");
    assert!(
        lock.status == 200 || lock.status == 201,
        "LOCK: {} {}",
        lock.status,
        String::from_utf8_lossy(lock.body())
    );
    let token = lock
        .header("lock-token")
        .map(|v| v.to_string())
        .unwrap_or_default();
    let lock_key = token
        .trim()
        .trim_start_matches('<')
        .trim_end_matches('>')
        .to_string();
    assert!(
        !lock_key.is_empty(),
        "LOCK must return a Lock-Token: {}",
        String::from_utf8_lossy(lock.body())
    );

    let buckets = s3::signed_request(s3_addr, "GET", "/", None, b"", "demo", "demo")
        .expect("list buckets");
    assert_eq!(buckets.status, 200, "{}", String::from_utf8_lossy(buckets.body()));
    let bucket_xml = String::from_utf8_lossy(buckets.body());
    assert!(
        !bucket_xml.contains(".webdav_locks"),
        "ListBuckets must not name the lock store: {bucket_xml}"
    );
    assert!(
        !bucket_xml.contains("x--2e7765626461765f6c6f636b73"),
        "ListBuckets must not expose escaped lock store: {bucket_xml}"
    );

    let hidden_bucket = ".webdav_locks";
    let hidden_esc = "x--2e7765626461765f6c6f636b73";
    for bucket in [hidden_bucket, hidden_esc] {
        let list = s3::list_objects_v2(s3_addr, bucket, "", 10, None).expect("s3 list hidden");
        assert_eq!(
            list.status, 404,
            "S3 LIST hidden bucket {bucket}: {}",
            String::from_utf8_lossy(list.body())
        );
        let get = s3::get_object(s3_addr, bucket, "token", "ONE").expect("s3 get hidden");
        assert_eq!(
            get.status, 404,
            "S3 GET hidden bucket {bucket}: {}",
            String::from_utf8_lossy(get.body())
        );
        let put = s3::put_object(s3_addr, bucket, "injected", b"x", "ONE").expect("s3 put hidden");
        assert_eq!(
            put.status, 404,
            "S3 PUT hidden bucket {bucket}: {}",
            String::from_utf8_lossy(put.body())
        );

        let copy_src = format!("/{bucket}/{lock_key}");
        let copy = s3::copy_object(s3_addr, "demo", "stolen-raw", &copy_src, "ONE")
            .expect("s3 copy from hidden lock store");
        assert_eq!(
            copy.status, 404,
            "S3 COPYOBJECT hidden copy-source bucket {bucket}: {}",
            String::from_utf8_lossy(copy.body())
        );
        let leaked = s3::get_object(s3_addr, "demo", "stolen-raw", "ONE").expect("get stolen");
        assert_eq!(
            leaked.status, 404,
            "copy from hidden store must not create destination object: {}",
            String::from_utf8_lossy(leaked.body())
        );
    }

    let pf_hidden = format!(
        "PROPFIND /{hidden_bucket}/ HTTP/1.1\r\n\
         Host: 127.0.0.1\r\n\
         Authorization: Basic ZGVtbzpkZW1v\r\n\
         Depth: 0\r\n\
         Content-Length: 0\r\n\
         Connection: close\r\n\r\n"
    );
    let pf = s3::http_roundtrip(webdav_addr, &pf_hidden, b"").expect("propfind hidden");
    assert_eq!(
        pf.status, 404,
        "PROPFIND hidden: {}",
        String::from_utf8_lossy(pf.body())
    );

    let copy_hidden = format!(
        "COPY /{hidden_bucket}/ HTTP/1.1\r\n\
         Host: 127.0.0.1\r\n\
         Authorization: Basic ZGVtbzpkZW1v\r\n\
         Destination: http://127.0.0.1/demo/copy-target\r\n\
         Depth: 0\r\n\
         Content-Length: 0\r\n\
         Connection: close\r\n\r\n"
    );
    let copy = s3::http_roundtrip(webdav_addr, &copy_hidden, b"").expect("copy hidden");
    assert_eq!(
        copy.status, 404,
        "COPY hidden: {}",
        String::from_utf8_lossy(copy.body())
    );

    let pf_user = format!(
        "PROPFIND /demo/hidden-probe HTTP/1.1\r\n\
         Host: 127.0.0.1\r\n\
         Authorization: Basic ZGVtbzpkZW1v\r\n\
         Depth: 0\r\n\
         Content-Length: 0\r\n\
         Connection: close\r\n\r\n"
    );
    let own = s3::http_roundtrip(webdav_addr, &pf_user, b"").expect("propfind user");
    assert_eq!(own.status, 207, "{}", String::from_utf8_lossy(own.body()));
    assert!(
        String::from_utf8_lossy(own.body()).contains("<D:lockdiscovery>"),
        "user lockdiscovery must work"
    );

    let unlock_head = format!(
        "UNLOCK /demo/hidden-probe HTTP/1.1\r\n\
         Host: 127.0.0.1\r\n\
         Authorization: Basic ZGVtbzpkZW1v\r\n\
         Lock-Token: {token}\r\n\
         X-SpaceStorage-Quorum: ONE\r\n\
         Content-Length: 0\r\n\
         Connection: close\r\n\r\n"
    );
    let unlocked = s3::http_roundtrip(webdav_addr, &unlock_head, b"").expect("unlock");
    assert_eq!(
        unlocked.status, 204,
        "UNLOCK: {}",
        String::from_utf8_lossy(unlocked.body())
    );
}

/// `031` FR-027: `DeleteBucket` upload emptiness must page `__s3_uploads`.
#[test]
fn s3_delete_bucket_multipart_upload_check_is_pagination_honest() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("");
    let pid = cluster.daemon_pid(0);
    let addr = cluster.s3_addr(0);
    let created = s3::create_bucket(addr, "mpudel", "ONE").expect("create bucket");
    assert_eq!(
        created.status,
        200,
        "{}",
        String::from_utf8_lossy(created.body())
    );
    let pad = "k".repeat(S3_LIST_KEY_BYTES.saturating_sub(16));
    for i in 0..S3_LIST_KEYS {
        let key = format!("obj/{i:05}-{pad}");
        let init = s3::signed_request(
            addr,
            "POST",
            &format!("/mpudel/{key}"),
            Some("uploads"),
            b"",
            "demo",
            "demo",
        )
        .expect("initiate multipart");
        assert!(
            (200..300).contains(&init.status),
            "mpu init {i}: {} {}",
            init.status,
            String::from_utf8_lossy(init.body())
        );
    }

    assert_pagination_rss_bounded(pid, S3_LIST_KEYS, S3_LIST_KEY_BYTES, || {
        let resp = s3::delete_bucket(addr, "mpudel", "ONE").expect("delete bucket");
        assert_eq!(
            resp.status,
            409,
            "bucket with in-progress uploads must refuse delete: {}",
            String::from_utf8_lossy(resp.body())
        );
        let body = String::from_utf8_lossy(resp.body());
        assert!(
            body.contains("BucketNotEmpty"),
            "expected BucketNotEmpty: {body}"
        );
    });
}

/// `031` SC-014: delimiter LIST continuation resumes after a CommonPrefix group
/// and does not repeat that prefix on the next page.
#[test]
fn s3_list_delimiter_continuation_does_not_repeat_prefix() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("");
    let addr = cluster.s3_addr(0);
    for key in ["a/1", "a/2", "b/1", "c"] {
        let resp = s3::put_object(addr, "demo", key, b"x", "ONE").expect("put object");
        assert_eq!(
            resp.status,
            200,
            "put {key}: {}",
            String::from_utf8_lossy(resp.body())
        );
    }
    let list = |token: Option<&str>| {
        let cont = token
            .map(|value| format!("&continuation-token={value}"))
            .unwrap_or_default();
        let query = format!("list-type=2&delimiter=/&max-keys=1{cont}");
        s3::signed_request(addr, "GET", "/demo", Some(&query), b"", "demo", "demo")
            .expect("delimiter list")
    };
    let first = list(None);
    assert_eq!(first.status, 200, "{}", String::from_utf8_lossy(first.body()));
    let first_body = String::from_utf8_lossy(first.body()).into_owned();
    assert!(
        first_body.contains("<Prefix>a/</Prefix>"),
        "first delimiter page: {first_body}"
    );
    assert!(
        !first_body.contains("<Prefix>b/</Prefix>"),
        "first delimiter page must stop at max-keys: {first_body}"
    );
    let token = xml_first_tag_value(&first_body, "NextContinuationToken")
        .unwrap_or_else(|| panic!("delimiter page must continue: {first_body}"));
    let second = list(Some(token.as_str()));
    assert_eq!(
        second.status,
        200,
        "{}",
        String::from_utf8_lossy(second.body())
    );
    let second_body = String::from_utf8_lossy(second.body());
    assert!(
        second_body.contains("<Prefix>b/</Prefix>"),
        "continuation must advance to the next prefix: {second_body}"
    );
    assert!(
        !second_body.contains("<Prefix>a/</Prefix>"),
        "continuation must not repeat the previous CommonPrefix: {second_body}"
    );
}

#[test]
fn catalog_page_bounded() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, mut cluster) = boot_one("");
    let pid = cluster.daemon_pid(0);
    let admin = cluster.admin(0);
    let materialized = catalog_schema_materialized_bytes_per_container();
    for i in 0..CATALOG_FIXTURE {
        let name = format!("cat{i:04}");
        let sql = catalog_fat_create_table_sql(&name);
        admin.console_query_sql("demo", &sql);
        cluster.wait_container_described(0, "demo", &name);
    }
    let expected_all: Vec<String> = (0..CATALOG_FIXTURE)
        .map(|i| format!("cat{i:04}"))
        .collect();
    let mut collected: Vec<String> = Vec::new();
    let mut first_cursor: Option<String> = None;
    assert_pagination_rss_bounded(pid, CATALOG_FIXTURE, materialized, || {
        let page = admin
            .ui_namespace_detail_page("demo", PAGE_LIMIT as u32, None)
            .expect("catalog page");
        let items = page["containers"]["items"]
            .as_array()
            .expect("container items");
        assert_eq!(items.len(), PAGE_LIMIT, "catalog page: {page}");
        let names: Vec<String> = items
            .iter()
            .map(|item| {
                item["name"]
                    .as_str()
                    .unwrap_or_else(|| panic!("container item missing name: {item}"))
                    .to_string()
            })
            .collect();
        assert_eq!(
            names,
            expected_all[..PAGE_LIMIT].to_vec(),
            "first catalog page content and sort order: {page}"
        );
        collected.extend(names);
        first_cursor = Some(
            page["containers"]["next_cursor"]
                .as_str()
                .unwrap_or_else(|| panic!("large namespace must page: {page}"))
                .to_string(),
        );
    });
    let mut cursor = first_cursor;
    let mut pages = 1usize;
    while let Some(current) = cursor {
        let page = admin
            .ui_namespace_detail_page("demo", PAGE_LIMIT as u32, Some(&current))
            .expect("catalog continuation page");
        let items = page["containers"]["items"]
            .as_array()
            .expect("container items");
        assert_eq!(
            items.len(),
            PAGE_LIMIT,
            "continuation page {pages} content: {page}"
        );
        for item in items {
            collected.push(
                item["name"]
                    .as_str()
                    .unwrap_or_else(|| panic!("container item missing name: {item}"))
                    .to_string(),
            );
        }
        pages += 1;
        assert!(pages <= 10, "catalog pagination did not terminate: {page}");
        cursor = page["containers"]["next_cursor"]
            .as_str()
            .map(str::to_string);
    }
    assert_eq!(
        collected, expected_all,
        "catalog pages must cover every container once in sorted order with no gaps"
    );
}

#[test]
fn version_log_page_bounded() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("");
    let pid = cluster.daemon_pid(0);
    let log_path = cluster
        .data_dir(0)
        .join("replication")
        .join("versions.jsonl");
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent).expect("version-log parent dir");
    }
    use spacestorage_storage::version_log::{StoredVersion, VersionLog, VERSION_LOG_FORMAT_MAJOR};
    use spacestorage_types::StorageModeChoice;
    let mut log = VersionLog::load(&log_path).expect("open version log");
    let value_blob: Vec<u8> = pagination_blob();
    for i in 0..FIXTURE_KEYS {
        let row = StoredVersion {
            op_id: uuid::Uuid::from_u128(i as u128 + 1),
            container_id: uuid::Uuid::from_u128(3),
            key: format!("k{i}").into_bytes(),
            value: value_blob.clone(),
            tombstone: false,
            domain_id: "lab".into(),
            physical_micros: 1_000 + i as u64,
            logical: 0,
            node_id: uuid::Uuid::from_u128(1),
            storage_mode: StorageModeChoice::Persistent,
            placement_generation: 1,
            token: None,
            format_major: VERSION_LOG_FORMAT_MAJOR,
        };
        log.append_fsync(&row).expect("append version-log line");
    }
    let admin = cluster.admin(0);
    let entry_key = |entry: &serde_json::Value| -> String {
        let bytes: Vec<u8> = entry["key"]
            .as_array()
            .unwrap_or_else(|| panic!("version-log key bytes missing: {entry}"))
            .iter()
            .map(|b| b.as_u64().expect("key byte") as u8)
            .collect();
        String::from_utf8(bytes).expect("utf8 key")
    };
    let mut keys: Vec<String> = Vec::new();
    let mut next_line: Option<u64> = None;
    assert_pagination_rss_bounded(pid, FIXTURE_KEYS, PAGINATION_RECORD_BYTES, || {
        let page = admin.version_log_page(None, PAGE_LIMIT as u32);
        let entries = page["entries"].as_array().expect("version log entries");
        assert_eq!(entries.len(), PAGE_LIMIT, "version log page: {page}");
        let page_keys: Vec<String> = entries.iter().map(&entry_key).collect();
        let expected: Vec<String> = (0..PAGE_LIMIT).map(|i| format!("k{i}")).collect();
        assert_eq!(page_keys, expected, "version-log first page content: {page}");
        for entry in entries {
            assert_eq!(
                entry["value_len"].as_u64(),
                Some(PAGINATION_RECORD_BYTES as u64),
                "version-log page must not load extra rows: {page}"
            );
        }
        keys.extend(page_keys);
        next_line = Some(
            page["next_line"]
                .as_u64()
                .unwrap_or_else(|| panic!("fixture larger than one page: {page}")),
        );
    });
    let mut after = next_line.expect("first version-log next_line");
    let mut pages = 1usize;
    loop {
        let page = admin.version_log_page(Some(after), PAGE_LIMIT as u32);
        let entries = page["entries"].as_array().expect("version log entries");
        if entries.is_empty() {
            assert!(
                page["next_line"].is_null(),
                "exhausted version-log page must not carry next_line: {page}"
            );
            break;
        }
        assert_eq!(entries.len(), PAGE_LIMIT, "continuation page: {page}");
        for entry in entries {
            assert_eq!(
                entry["value_len"].as_u64(),
                Some(PAGINATION_RECORD_BYTES as u64),
                "version-log continuation content: {page}"
            );
            keys.push(entry_key(entry));
        }
        pages += 1;
        assert!(pages <= 10, "version-log pagination did not terminate: {page}");
        match page["next_line"].as_u64() {
            Some(next) => {
                assert!(next > after, "version-log cursor must advance: {page}");
                after = next;
            }
            None => break,
        }
    }
    let expected_all: Vec<String> = (0..FIXTURE_KEYS).map(|i| format!("k{i}")).collect();
    assert_eq!(
        keys, expected_all,
        "version-log pages must cover every entry once in log order with no gaps"
    );
}

#[test]
fn opensearch_search_page_bounded() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let search_port = free_port();
    let extra = format!(
        "entrypoint search {{ address 127.0.0.1; port {search_port}; handler elasticsearch; plaintext; }}\n"
    );
    let root = tempfile::tempdir().expect("tempdir");
    kill_stray_daemons_for_cluster_root(root.path());
    let mut cluster = Cluster::create(root.path());
    let idx = cluster.spawn(&NodePlan {
        name: "os-page".into(),
        az: "a".into(),
        bootstrap: true,
        seed: None,
        join_token: None,
        production_profile: false,
        transport: TransportLabOptions::default(),
        limit_lab: ProtocolLimitLabOptions {
            extra_entrypoints: extra,
            ..ProtocolLimitLabOptions::default()
        },
    });
    cluster.wait_ready(idx);
    let pid = cluster.daemon_pid(0);
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], search_port));
    let index = "pageidx";
    let mapping_body = r#"{"settings":{"number_of_shards":1},"mappings":{"properties":{"id":{"type":"keyword"},"payload":{"type":"text","index":false}}}}"#;
    let mapping = format!(
        "PUT /{index} HTTP/1.1\r\n\
         Host: 127.0.0.1\r\n\
         Authorization: Basic ZGVtbzpkZW1v\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n\
         {mapping_body}",
        mapping_body.len()
    );
    let mut stream = std::net::TcpStream::connect(addr).expect("os connect");
    stream.write_all(mapping.as_bytes()).expect("create index");
    let mut buf = [0u8; 4096];
    let _ = stream.read(&mut buf);
    const OS_DOCS: usize = 40;
    let blob = String::from_utf8(pagination_blob()).expect("pagination blob utf8");
    for i in 0..OS_DOCS {
        let doc = format!(r#"{{"id":"doc{i:04}","payload":"{blob}"}}"#);
        let put = format!(
            "PUT /{index}/_doc/id{i:04}?refresh=wait_for HTTP/1.1\r\n\
             Host: 127.0.0.1\r\n\
             Authorization: Basic ZGVtbzpkZW1v\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n\
             {doc}",
            doc.len()
        );
        let mut stream = std::net::TcpStream::connect(addr).expect("index connect");
        stream.write_all(put.as_bytes()).expect("index doc");
        let mut raw = Vec::new();
        let mut chunk = [0u8; 2048];
        loop {
            let n = stream.read(&mut chunk).unwrap_or(0);
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&chunk[..n]);
        }
        let status = String::from_utf8_lossy(&raw);
        let code = status
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse::<u16>().ok())
            .unwrap_or(0);
        assert!(
            (200..300).contains(&code),
            "index doc {i}: status {code} body {status}"
        );
        // One segment per document so a paged `_search` does not decompress the
        // whole fixture's stored column on the first hit (`031` T084).
        let flush = format!(
            "POST /{index}/_flush HTTP/1.1\r\n\
             Host: 127.0.0.1\r\n\
             Authorization: Basic ZGVtbzpkZW1v\r\n\
             Content-Length: 0\r\n\
             Connection: close\r\n\r\n"
        );
        let mut stream = std::net::TcpStream::connect(addr).expect("flush connect");
        stream.write_all(flush.as_bytes()).expect("flush index");
        let mut scratch = [0u8; 512];
        let _ = stream.read(&mut scratch);
    }
    let force_merge = format!(
        "POST /{index}/_forcemerge?max_num_segments={OS_DOCS} HTTP/1.1\r\n\
         Host: 127.0.0.1\r\n\
         Authorization: Basic ZGVtbzpkZW1v\r\n\
         Content-Length: 0\r\n\
         Connection: close\r\n\r\n"
    );
    let mut stream = std::net::TcpStream::connect(addr).expect("forcemerge connect");
    stream
        .write_all(force_merge.as_bytes())
        .expect("forcemerge index");
    let mut scratch = [0u8; 512];
    let _ = stream.read(&mut scratch);
    let search_page = |from: usize| -> serde_json::Value {
        let search_body = format!(
            r#"{{"from":{from},"size":{PAGE_LIMIT},"_source":{{"includes":["id","payload"]}},"query":{{"match_all":{{}}}}}}"#
        );
        let req = format!(
            "POST /{index}/_search HTTP/1.1\r\n\
             Host: 127.0.0.1\r\n\
             Authorization: Basic ZGVtbzpkZW1v\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n\
             {search_body}",
            search_body.len()
        );
        let mut stream = std::net::TcpStream::connect(addr).expect("search connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .expect("search read timeout");
        stream.write_all(req.as_bytes()).expect("search");
        let mut raw = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => raw.extend_from_slice(&chunk[..n]),
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    panic!("search response timed out")
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => panic!("search read: {e}"),
            }
        }
        let body = String::from_utf8_lossy(&raw);
        let json_start = body.find('{').unwrap_or(0);
        serde_json::from_str(&body[json_start..]).unwrap_or_else(|e| {
            panic!("search json: {e} (status line {:?})", body.lines().next())
        })
    };
    let mut ids: Vec<String> = Vec::new();
    let collect_hits = |parsed: &serde_json::Value, ids: &mut Vec<String>| {
        let hits = parsed["hits"]["hits"].as_array().unwrap_or_else(|| {
            panic!("search hits missing: {parsed}");
        });
        for hit in hits {
            let id = hit["_source"]["id"]
                .as_str()
                .or_else(|| hit["_id"].as_str())
                .unwrap_or_else(|| panic!("search hit missing id: {hit}"))
                .to_string();
            assert_eq!(
                hit["_source"]["payload"].as_str().map(str::len),
                Some(PAGINATION_RECORD_BYTES),
                "search hit payload content: {hit}"
            );
            ids.push(id);
        }
        hits.len()
    };
    assert_pagination_rss_bounded(pid, OS_DOCS, PAGINATION_RECORD_BYTES, || {
        let parsed = search_page(0);
        let hits_len = collect_hits(&parsed, &mut ids);
        assert_eq!(hits_len, PAGE_LIMIT, "search first page: {parsed}");
        assert!(
            parsed["hits"]["total"]["value"]
                .as_u64()
                .unwrap_or(0) >= OS_DOCS as u64,
            "indexed fixture size: {parsed}"
        );
    });
    let mut from = PAGE_LIMIT;
    let mut pages = 1usize;
    loop {
        let parsed = search_page(from);
        let hits_len = collect_hits(&parsed, &mut ids);
        if hits_len == 0 {
            break;
        }
        assert_eq!(
            hits_len, PAGE_LIMIT,
            "search continuation page {pages}: {parsed}"
        );
        from += hits_len;
        pages += 1;
        assert!(pages <= 10, "search pagination did not terminate: {parsed}");
    }
    ids.sort();
    let expected_ids: Vec<String> = (0..OS_DOCS).map(|i| format!("doc{i:04}")).collect();
    assert_eq!(
        ids, expected_ids,
        "search pages must cover every document once with no gaps"
    );
}

fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(data)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn s3_refusal_text(resp: &s3::HttpResponse) -> String {
    String::from_utf8_lossy(resp.body()).into_owned()
}

fn assert_protocol_limit(resp: &s3::HttpResponse, label: &str) {
    let text = s3_refusal_text(resp);
    assert!(
        !(200..300).contains(&resp.status),
        "{label} must be refused: {} {text}",
        resp.status
    );
    assert!(
        text.contains("protocol limit exceeded"),
        "{label} must name the protocol limit: {} {text}",
        resp.status
    );
    assert!(
        !text.contains("limit:value"),
        "{label} must enforce max_request_bytes independently of max_value: {text}"
    );
}

fn signed_aws_streaming_put(
    addr: std::net::SocketAddr,
    path: &str,
    body: &[u8],
) -> s3::HttpResponse {
    signed_aws_streaming_put_chunks(addr, path, body, body.len().max(1))
}

fn signed_aws_streaming_put_chunks(
    addr: std::net::SocketAddr,
    path: &str,
    body: &[u8],
    chunk_size: usize,
) -> s3::HttpResponse {
    let (amz_date, credential_date) = spacestorage_handler_s3::amz_now();
    let mode = "STREAMING-AWS4-HMAC-SHA256-PAYLOAD";
    let headers = [
        ("host", "127.0.0.1"),
        ("x-amz-date", amz_date.as_str()),
        ("x-amz-content-sha256", mode),
    ];
    let signed = spacestorage_handler_s3::SigV4Request {
        method: "PUT",
        uri_path: path,
        query: None,
        headers: &headers,
        payload_hash: mode,
    };
    let authorization = spacestorage_handler_s3::sign_request(
        "demo",
        "demo",
        &signed,
        &amz_date,
        &credential_date,
        "us-east-1",
        "s3",
        &["host", "x-amz-content-sha256", "x-amz-date"],
    );
    let seed = authorization
        .split("Signature=")
        .nth(1)
        .expect("seed signature");
    let scope = format!("{credential_date}/us-east-1/s3/aws4_request");
    let chunk_size = chunk_size.max(1);
    let mut framed = Vec::new();
    let mut previous = seed.to_string();
    if body.is_empty() {
        let sig = spacestorage_handler_s3::sign_chunk(
            "demo",
            &credential_date,
            "us-east-1",
            "s3",
            &spacestorage_handler_s3::chunk_string_to_sign(&amz_date, &scope, &previous, b""),
        );
        framed.extend_from_slice(format!("0;chunk-signature={sig}\r\n\r\n").as_bytes());
    } else {
        for chunk in body.chunks(chunk_size) {
            let sig = spacestorage_handler_s3::sign_chunk(
                "demo",
                &credential_date,
                "us-east-1",
                "s3",
                &spacestorage_handler_s3::chunk_string_to_sign(
                    &amz_date, &scope, &previous, chunk,
                ),
            );
            framed.extend_from_slice(format!("{:x};chunk-signature={sig}\r\n", chunk.len()).as_bytes());
            framed.extend_from_slice(chunk);
            framed.extend_from_slice(b"\r\n");
            previous = sig;
        }
        let sig0 = spacestorage_handler_s3::sign_chunk(
            "demo",
            &credential_date,
            "us-east-1",
            "s3",
            &spacestorage_handler_s3::chunk_string_to_sign(&amz_date, &scope, &previous, b""),
        );
        framed.extend_from_slice(format!("0;chunk-signature={sig0}\r\n\r\n").as_bytes());
    }
    let head = format!(
        "PUT {path} HTTP/1.1\r\n\
         Host: 127.0.0.1\r\n\
         x-amz-date: {amz_date}\r\n\
         x-amz-content-sha256: {mode}\r\n\
         Authorization: {authorization}\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        framed.len()
    );
    s3::http_roundtrip(addr, &head, &framed).expect("signed aws streaming")
}

fn signed_raw(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    query: Option<&str>,
    payload_hash: &str,
    extra_headers: &str,
    wire_body: &[u8],
) -> s3::HttpResponse {
    let (amz_date, credential_date) = spacestorage_handler_s3::amz_now();
    let headers = [
        ("host", "127.0.0.1"),
        ("x-amz-date", amz_date.as_str()),
        ("x-amz-content-sha256", payload_hash),
    ];
    let signed = spacestorage_handler_s3::SigV4Request {
        method,
        uri_path: path,
        query,
        headers: &headers,
        payload_hash,
    };
    let authorization = spacestorage_handler_s3::sign_request(
        "demo",
        "demo",
        &signed,
        &amz_date,
        &credential_date,
        "us-east-1",
        "s3",
        &["host", "x-amz-date", "x-amz-content-sha256"],
    );
    let target = match query {
        Some(q) => format!("{path}?{q}"),
        None => path.to_string(),
    };
    let head = format!(
        "{method} {target} HTTP/1.1\r\n\
         Host: 127.0.0.1\r\n\
         x-amz-date: {amz_date}\r\n\
         x-amz-content-sha256: {payload_hash}\r\n\
         Authorization: {authorization}\r\n\
         {extra_headers}\
         Connection: close\r\n\r\n"
    );
    s3::http_roundtrip(addr, &head, wire_body).expect("signed raw")
}

/// `031` T113: `max_request_bytes` below `max_value` on every S3 PUT shape.
#[test]
fn s3_request_limit_matrix_independent_of_max_value() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let snippet = "limits {\n  max_value 8KiB;\n}\nprotocols {\n  s3 { max_request_bytes 4KiB; }\n}";
    let (_root, cluster) = boot_one(snippet);
    let addr = cluster.s3_addr(0);

    let at_limit = vec![b'a'; 4096];
    let accepted = s3::signed_put_object(addr, "demo", "at-limit", &at_limit, "demo", "demo")
        .expect("at-limit put");
    assert!(
        (200..300).contains(&accepted.status),
        "request exactly at max_request_bytes must be accepted: {} {}",
        accepted.status,
        s3_refusal_text(&accepted)
    );

    let over = vec![b'b'; 4097];
    let buffered = s3::signed_put_object(addr, "demo", "over-buf", &over, "demo", "demo")
        .expect("buffered oversize");
    assert_protocol_limit(&buffered, "buffered PUT");

    let mut chunked_wire = format!("{:x}\r\n", over.len()).into_bytes();
    chunked_wire.extend_from_slice(&over);
    chunked_wire.extend_from_slice(b"\r\n0\r\n\r\n");
    let chunked = signed_raw(
        addr,
        "PUT",
        "/demo/over-chunked",
        None,
        &sha256_hex(&over),
        "Transfer-Encoding: chunked\r\n",
        &chunked_wire,
    );
    assert_protocol_limit(&chunked, "chunked PUT");

    // Each chunk stays under the cap; only the decoded total exceeds it.
    let first = vec![b'm'; 3000];
    let second = vec![b'n'; 3000];
    let mut multi = format!("{:x}\r\n", first.len()).into_bytes();
    multi.extend_from_slice(&first);
    multi.extend_from_slice(b"\r\n");
    multi.extend_from_slice(format!("{:x}\r\n", second.len()).as_bytes());
    multi.extend_from_slice(&second);
    multi.extend_from_slice(b"\r\n0\r\n\r\n");
    let mut decoded = first.clone();
    decoded.extend_from_slice(&second);
    let multi_put = signed_raw(
        addr,
        "PUT",
        "/demo/over-multi",
        None,
        &sha256_hex(&decoded),
        "Transfer-Encoding: chunked\r\n",
        &multi,
    );
    assert_protocol_limit(&multi_put, "multi-chunk PUT");

    let mut trailers = b"5\r\nhello\r\n0\r\n".to_vec();
    for _ in 0..20 {
        trailers.extend_from_slice(b"X-Trailer: ");
        trailers.extend_from_slice(&[b't'; 4000]);
        trailers.extend_from_slice(b"\r\n");
    }
    trailers.extend_from_slice(b"\r\n");
    let trailer_put = signed_raw(
        addr,
        "PUT",
        "/demo/over-trailer",
        None,
        &sha256_hex(b"hello"),
        "Transfer-Encoding: chunked\r\n",
        &trailers,
    );
    assert_protocol_limit(&trailer_put, "unbounded chunked trailers");

    let aws_body = vec![b'c'; 4097];
    let mut aws_wire = format!("{:x}\r\n", aws_body.len()).into_bytes();
    aws_wire.extend_from_slice(&aws_body);
    aws_wire.extend_from_slice(b"\r\n0\r\n\r\n");
    let aws = signed_raw(
        addr,
        "PUT",
        "/demo/over-aws",
        None,
        "STREAMING-UNSIGNED-PAYLOAD-TRAILER",
        &format!("Content-Length: {}\r\n", aws_wire.len()),
        &aws_wire,
    );
    assert_protocol_limit(&aws, "AWS streaming PUT");

    let signed_aws = signed_aws_streaming_put(addr, "/demo/over-aws-signed", &aws_body);
    assert_protocol_limit(&signed_aws, "signed AWS streaming PUT");

    let created = s3::signed_request(
        addr,
        "POST",
        "/demo/mp-limit",
        Some("uploads"),
        b"",
        "demo",
        "demo",
    )
    .expect("initiate multipart");
    assert!(
        (200..300).contains(&created.status),
        "multipart initiate: {} {}",
        created.status,
        s3_refusal_text(&created)
    );
    let xml = String::from_utf8_lossy(created.body());
    let upload_id = xml
        .split("<UploadId>")
        .nth(1)
        .and_then(|rest| rest.split("</UploadId>").next())
        .unwrap_or_else(|| panic!("missing UploadId: {xml}"))
        .to_string();
    let part_query = format!("partNumber=1&uploadId={upload_id}");
    let part = s3::signed_request(
        addr,
        "PUT",
        "/demo/mp-limit",
        Some(&part_query),
        &over,
        "demo",
        "demo",
    )
    .expect("upload part");
    assert_protocol_limit(&part, "multipart upload part");

    let part_chunked = signed_raw(
        addr,
        "PUT",
        "/demo/mp-limit",
        Some(&part_query),
        &sha256_hex(&over),
        "Transfer-Encoding: chunked\r\n",
        &{
            let mut wire = format!("{:x}\r\n", over.len()).into_bytes();
            wire.extend_from_slice(&over);
            wire.extend_from_slice(b"\r\n0\r\n\r\n");
            wire
        },
    );
    assert_protocol_limit(&part_chunked, "chunked multipart upload part");

    let pad = "x".repeat(70 * 1024);
    let huge = format!(
        "GET /demo/at-limit HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Pad: {pad}\r\nConnection: close\r\n\r\n"
    );
    let header_resp = s3::http_roundtrip(addr, &huge, b"").expect("oversized header");
    assert_protocol_limit(&header_resp, "oversized S3 header");

    // A request line with no CRLF must be refused once the header bound is
    // crossed, before the handshake peek can retain an unbounded buffer.
    let mut unterminated = TcpStream::connect(addr).expect("unterminated connect");
    unterminated
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    let _ = unterminated.write_all(&vec![b'A'; 70 * 1024]);
    let refused = read_refusal_bytes(&mut unterminated);
    let refused_text = String::from_utf8_lossy(&refused);
    assert!(
        refused_text.contains("protocol limit exceeded"),
        "unterminated S3 header must be refused at the bound: {refused_text}"
    );

    let at_chunked = vec![b'e'; 4096];
    let mut at_wire = format!("{:x}\r\n", at_chunked.len()).into_bytes();
    at_wire.extend_from_slice(&at_chunked);
    at_wire.extend_from_slice(b"\r\n0\r\n\r\n");
    let accepted_chunked = signed_raw(
        addr,
        "PUT",
        "/demo/at-chunked",
        None,
        &sha256_hex(&at_chunked),
        "Transfer-Encoding: chunked\r\n",
        &at_wire,
    );
    assert!(
        (200..300).contains(&accepted_chunked.status),
        "chunked PUT exactly at max_request_bytes must be accepted: {} {}",
        accepted_chunked.status,
        s3_refusal_text(&accepted_chunked)
    );

    // Framed Content-Length is larger than the decoded payload. The decoded
    // size, not the wire length, is what `max_request_bytes` admits.
    let at_aws = vec![b'f'; 4096];
    let accepted_aws = signed_aws_streaming_put(addr, "/demo/at-aws", &at_aws);
    assert!(
        (200..300).contains(&accepted_aws.status),
        "AWS streaming PUT exactly at max_request_bytes must be accepted: {} {}",
        accepted_aws.status,
        s3_refusal_text(&accepted_aws)
    );
    let at_unsigned = {
        let mut wire = format!("{:x}\r\n", at_aws.len()).into_bytes();
        wire.extend_from_slice(&at_aws);
        wire.extend_from_slice(b"\r\n0\r\n\r\n");
        signed_raw(
            addr,
            "PUT",
            "/demo/at-aws-unsigned",
            None,
            "STREAMING-UNSIGNED-PAYLOAD-TRAILER",
            &format!("Content-Length: {}\r\n", wire.len()),
            &wire,
        )
    };
    assert!(
        (200..300).contains(&at_unsigned.status),
        "unsigned AWS streaming PUT exactly at max_request_bytes must be accepted: {} {}",
        at_unsigned.status,
        s3_refusal_text(&at_unsigned)
    );

    let part_at = vec![b'g'; 4096];
    let part_ok = s3::signed_request(
        addr,
        "PUT",
        "/demo/mp-limit",
        Some(&part_query),
        &part_at,
        "demo",
        "demo",
    )
    .expect("at-limit upload part");
    assert!(
        (200..300).contains(&part_ok.status),
        "multipart part exactly at max_request_bytes must be accepted: {} {}",
        part_ok.status,
        s3_refusal_text(&part_ok)
    );
}

/// Large Content-Length takes the streamed PUT path; the cap still applies.
#[test]
fn s3_large_content_length_respects_max_request_bytes() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let snippet =
        "limits {\n  max_value 1MiB;\n}\nprotocols {\n  s3 { max_request_bytes 128KiB; }\n}";
    let (_root, cluster) = boot_one(snippet);
    let addr = cluster.s3_addr(0);
    let at_limit = vec![b'd'; 128 * 1024];
    let accepted = s3::signed_put_object(addr, "demo", "large-at", &at_limit, "demo", "demo")
        .expect("large at-limit");
    assert!(
        (200..300).contains(&accepted.status),
        "128KiB streamed PUT at the cap must be accepted: {} {}",
        accepted.status,
        s3_refusal_text(&accepted)
    );
    let over = vec![b'e'; 128 * 1024 + 1];
    let refused = s3::signed_put_object(addr, "demo", "large-over", &over, "demo", "demo")
        .expect("large oversize");
    assert_protocol_limit(&refused, "large Content-Length PUT");

    // 16-byte signed chunks make framed Content-Length exceed 4 * max_request
    // even when the decoded body is exactly the cap. The decoded size is the
    // limit; framing overhead must not refuse that request.
    let accepted_small = signed_aws_streaming_put_chunks(addr, "/demo/at-aws-small", &at_limit, 16);
    assert!(
        (200..300).contains(&accepted_small.status),
        "AWS streaming PUT at max_request_bytes in 16-byte chunks must be accepted: {} {}",
        accepted_small.status,
        s3_refusal_text(&accepted_small)
    );
    let refused_small = signed_aws_streaming_put_chunks(addr, "/demo/over-aws-small", &over, 16);
    assert_protocol_limit(&refused_small, "AWS streaming PUT over max_request_bytes in 16-byte chunks");
}

/// Production-profile S3 shape matrix: provisioned SigV4, `max_request_bytes`
/// below `max_value`, streamed and buffered refusals on the live listener.
#[test]
fn production_profile_s3_request_limit_matrix() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let snippet = "limits {\n  max_value 8KiB;\n}\nprotocols {\n  s3 { max_request_bytes 4KiB; }\n}";
    let root = tempfile::tempdir().expect("tempdir");
    kill_stray_daemons_for_cluster_root(root.path());
    let mut cluster = Cluster::create(root.path());
    let idx = cluster.spawn(&NodePlan {
        name: "prod-s3-limits".into(),
        az: "a".into(),
        bootstrap: true,
        seed: None,
        join_token: None,
        production_profile: true,
        transport: lab_transport_for_production_profile(true),
        limit_lab: ProtocolLimitLabOptions {
            protocols_snippet: snippet.into(),
            extra_entrypoints: String::new(),
        },
    });
    cluster.wait_ready(idx);
    cluster.create_committed_container("demo", "obj", "object_collection", &[0]);
    let admin = cluster.admin(0);
    admin.provision_tenant_principal_via_admin("s3limits", "s3-limit-pw", "demo");
    let token = cluster.admin_token().to_string();
    let created = admin.post_with_bearer(
        "/v1/access-keys",
        &token,
        &serde_json::to_vec(&serde_json::json!({
            "login": "s3limits",
            "namespace": "demo",
            "access_key_id": "AKIAS3LIMIT031",
            "secret": "s3-limit-secret",
        }))
        .unwrap(),
    );
    assert!(
        (200..300).contains(&created.status),
        "create access key → {} {}",
        created.status,
        created.text()
    );
    let addr = cluster.s3_addr(0);
    let wait = Instant::now() + Duration::from_secs(30);
    loop {
        match s3::signed_put_object(
            addr,
            "demo",
            "ready",
            b"ok",
            "AKIAS3LIMIT031",
            "s3-limit-secret",
        ) {
            Ok(resp) if (200..300).contains(&resp.status) => break,
            _ if Instant::now() > wait => panic!("production S3 key never became usable"),
            _ => std::thread::sleep(Duration::from_millis(200)),
        }
    }

    let at_limit = vec![b'a'; 4096];
    let accepted = s3::signed_put_object(
        addr,
        "demo",
        "at-limit",
        &at_limit,
        "AKIAS3LIMIT031",
        "s3-limit-secret",
    )
    .expect("at-limit put");
    assert!(
        (200..300).contains(&accepted.status),
        "production request exactly at max_request_bytes must be accepted: {} {}",
        accepted.status,
        s3_refusal_text(&accepted)
    );

    let over = vec![b'b'; 4097];
    let buffered = s3::signed_put_object(
        addr,
        "demo",
        "over-buf",
        &over,
        "AKIAS3LIMIT031",
        "s3-limit-secret",
    )
    .expect("buffered oversize");
    assert_protocol_limit(&buffered, "production buffered PUT");

    let mut chunked_wire = format!("{:x}\r\n", over.len()).into_bytes();
    chunked_wire.extend_from_slice(&over);
    chunked_wire.extend_from_slice(b"\r\n0\r\n\r\n");
    let chunked = signed_raw_as(
        addr,
        "PUT",
        "/demo/over-chunked",
        None,
        &sha256_hex(&over),
        "Transfer-Encoding: chunked\r\n",
        &chunked_wire,
        "AKIAS3LIMIT031",
        "s3-limit-secret",
    );
    assert_protocol_limit(&chunked, "production chunked PUT");

    let aws = signed_aws_streaming_put_as(
        addr,
        "/demo/over-aws",
        &over,
        "AKIAS3LIMIT031",
        "s3-limit-secret",
    );
    assert_protocol_limit(&aws, "production AWS streaming PUT");

    let created_mp = s3::signed_request(
        addr,
        "POST",
        "/demo/mp-limit",
        Some("uploads"),
        b"",
        "AKIAS3LIMIT031",
        "s3-limit-secret",
    )
    .expect("initiate multipart");
    assert!(
        (200..300).contains(&created_mp.status),
        "production multipart initiate: {} {}",
        created_mp.status,
        s3_refusal_text(&created_mp)
    );
    let xml = String::from_utf8_lossy(created_mp.body());
    let upload_id = xml
        .split("<UploadId>")
        .nth(1)
        .and_then(|rest| rest.split("</UploadId>").next())
        .unwrap_or_else(|| panic!("missing UploadId: {xml}"))
        .to_string();
    let part_query = format!("partNumber=1&uploadId={upload_id}");
    let part = s3::signed_request(
        addr,
        "PUT",
        "/demo/mp-limit",
        Some(&part_query),
        &over,
        "AKIAS3LIMIT031",
        "s3-limit-secret",
    )
    .expect("upload part");
    assert_protocol_limit(&part, "production multipart upload part");

    let pad = "x".repeat(70 * 1024);
    let huge = format!(
        "GET /demo/at-limit HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Pad: {pad}\r\nConnection: close\r\n\r\n"
    );
    let header_resp = s3::http_roundtrip(addr, &huge, b"").expect("oversized header");
    assert_protocol_limit(&header_resp, "production oversized S3 header");
}

fn signed_raw_as(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    query: Option<&str>,
    payload_hash: &str,
    extra_headers: &str,
    wire_body: &[u8],
    access_key: &str,
    secret: &str,
) -> s3::HttpResponse {
    let (amz_date, credential_date) = spacestorage_handler_s3::amz_now();
    let headers = [
        ("host", "127.0.0.1"),
        ("x-amz-date", amz_date.as_str()),
        ("x-amz-content-sha256", payload_hash),
    ];
    let signed = spacestorage_handler_s3::SigV4Request {
        method,
        uri_path: path,
        query,
        headers: &headers,
        payload_hash,
    };
    let authorization = spacestorage_handler_s3::sign_request(
        secret,
        access_key,
        &signed,
        &amz_date,
        &credential_date,
        "us-east-1",
        "s3",
        &["host", "x-amz-date", "x-amz-content-sha256"],
    );
    let target = match query {
        Some(q) => format!("{path}?{q}"),
        None => path.to_string(),
    };
    let head = format!(
        "{method} {target} HTTP/1.1\r\n\
         Host: 127.0.0.1\r\n\
         x-amz-date: {amz_date}\r\n\
         x-amz-content-sha256: {payload_hash}\r\n\
         Authorization: {authorization}\r\n\
         {extra_headers}\
         Connection: close\r\n\r\n"
    );
    s3::http_roundtrip(addr, &head, wire_body).expect("signed raw as")
}

fn signed_aws_streaming_put_as(
    addr: std::net::SocketAddr,
    path: &str,
    body: &[u8],
    access_key: &str,
    secret: &str,
) -> s3::HttpResponse {
    let (amz_date, credential_date) = spacestorage_handler_s3::amz_now();
    let mode = "STREAMING-AWS4-HMAC-SHA256-PAYLOAD";
    let headers = [
        ("host", "127.0.0.1"),
        ("x-amz-date", amz_date.as_str()),
        ("x-amz-content-sha256", mode),
    ];
    let signed = spacestorage_handler_s3::SigV4Request {
        method: "PUT",
        uri_path: path,
        query: None,
        headers: &headers,
        payload_hash: mode,
    };
    let authorization = spacestorage_handler_s3::sign_request(
        secret,
        access_key,
        &signed,
        &amz_date,
        &credential_date,
        "us-east-1",
        "s3",
        &["host", "x-amz-content-sha256", "x-amz-date"],
    );
    let framed = aws_streaming_body(body, body.len().max(1), secret, &amz_date, &credential_date, &authorization);
    let head = format!(
        "PUT {path} HTTP/1.1\r\n\
         Host: 127.0.0.1\r\n\
         x-amz-date: {amz_date}\r\n\
         x-amz-content-sha256: {mode}\r\n\
         Authorization: {authorization}\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        framed.len()
    );
    s3::http_roundtrip(addr, &head, &framed).expect("signed aws streaming as")
}

fn aws_streaming_body(
    body: &[u8],
    chunk_size: usize,
    secret: &str,
    amz_date: &str,
    credential_date: &str,
    authorization: &str,
) -> Vec<u8> {
    let seed = authorization
        .split("Signature=")
        .nth(1)
        .expect("seed signature");
    let scope = format!("{credential_date}/us-east-1/s3/aws4_request");
    let chunk_size = chunk_size.max(1);
    let mut framed = Vec::new();
    let mut previous = seed.to_string();
    if body.is_empty() {
        let sig = spacestorage_handler_s3::sign_chunk(
            secret,
            credential_date,
            "us-east-1",
            "s3",
            &spacestorage_handler_s3::chunk_string_to_sign(amz_date, &scope, &previous, b""),
        );
        framed.extend_from_slice(format!("0;chunk-signature={sig}\r\n\r\n").as_bytes());
    } else {
        for chunk in body.chunks(chunk_size) {
            let sig = spacestorage_handler_s3::sign_chunk(
                secret,
                credential_date,
                "us-east-1",
                "s3",
                &spacestorage_handler_s3::chunk_string_to_sign(amz_date, &scope, &previous, chunk),
            );
            framed.extend_from_slice(
                format!("{:x};chunk-signature={sig}\r\n", chunk.len()).as_bytes(),
            );
            framed.extend_from_slice(chunk);
            framed.extend_from_slice(b"\r\n");
            previous = sig;
        }
        let sig0 = spacestorage_handler_s3::sign_chunk(
            secret,
            credential_date,
            "us-east-1",
            "s3",
            &spacestorage_handler_s3::chunk_string_to_sign(amz_date, &scope, &previous, b""),
        );
        framed.extend_from_slice(format!("0;chunk-signature={sig0}\r\n\r\n").as_bytes());
    }
    framed
}

#[test]
fn cassandra_idle_close_after_handshake() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("protocols {\n  cassandra { idle_timeout 1s; }\n}");
    let client = support::cassandra::CqlClient::connect(cluster.cassandra_addr(0))
        .expect("cassandra handshake");
    let mut stream = client.into_stream();
    std::thread::sleep(Duration::from_millis(2500));
    assert_idle_eof(&mut stream, "Cassandra idle");
}

#[test]
fn cassandra_idle_dribble_closes_on_idle() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("protocols {\n  cassandra { idle_timeout 1s; }\n}");
    let client = support::cassandra::CqlClient::connect(cluster.cassandra_addr(0))
        .expect("cassandra handshake");
    let mut stream = client.into_stream();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("cassandra dribble read timeout");
    let frame = cassandra_simple_query_frame("SELECT key FROM system.local LIMIT 1");
    let dribble_until = Instant::now() + Duration::from_millis(2500);
    dribble_tail(&mut stream, &frame, dribble_until);
    read_expect_idle_close(&mut stream, "Cassandra post-handshake dribble idle");
}

#[test]
fn mongodb_idle_close_after_handshake() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("protocols {\n  mongodb { idle_timeout 1s; }\n}");
    let mut session = support::mongodb::MongoSession::connect_as(
        cluster.mongodb_addr(0),
        support::mongodb::MongoCreds {
            login: "demo",
            password: "demo",
            auth_source: "demo",
        },
    )
    .expect("mongodb handshake");
    let ping = session.command("demo", doc! { "ping": 1i32 });
    assert_eq!(ping.get_f64("ok").unwrap_or(0.0), 1.0, "mongo ping: {ping:?}");
    std::thread::sleep(Duration::from_millis(2500));
    let after = session.try_command("demo", doc! { "ping": 1i32 });
    assert!(
        after.is_err() || after.as_ref().ok().and_then(|doc| doc.get_f64("ok").ok()) != Some(1.0),
        "MongoDB idle connection must close after handshake: {after:?}"
    );
}

#[test]
fn mongodb_idle_dribble_closes_on_idle() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("protocols {\n  mongodb { idle_timeout 1s; }\n}");
    let mut session = support::mongodb::MongoSession::connect_as(
        cluster.mongodb_addr(0),
        support::mongodb::MongoCreds {
            login: "demo",
            password: "demo",
            auth_source: "demo",
        },
    )
    .expect("mongodb handshake");
    let ping = session.command("demo", doc! { "ping": 1i32 });
    assert_eq!(ping.get_f64("ok").unwrap_or(0.0), 1.0, "mongo ping: {ping:?}");
    let (mut stream, request_id) = session.into_tcp_stream();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("mongodb dribble read timeout");
    let frame = mongodb::op_msg_frame(request_id + 1, doc! { "ping": 1i32 });
    let dribble_until = Instant::now() + Duration::from_millis(2500);
    dribble_tail(&mut stream, &frame, dribble_until);
    read_expect_idle_close(&mut stream, "MongoDB post-handshake dribble idle");
}

#[test]
fn opensearch_idle_close_after_handshake() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let search_port = support::cluster::free_port();
    let extra = format!(
        "entrypoint opensearch {{ address 127.0.0.1; port {search_port}; handler elasticsearch; plaintext; }}\n"
    );
    let root = tempfile::tempdir().expect("tempdir");
    kill_stray_daemons_for_cluster_root(root.path());
    let mut cluster = Cluster::create(root.path());
    let idx = cluster.spawn(&NodePlan {
        name: "os-idle".into(),
        az: "a".into(),
        bootstrap: true,
        seed: None,
        join_token: None,
        production_profile: false,
        transport: TransportLabOptions::default(),
        limit_lab: ProtocolLimitLabOptions {
            protocols_snippet: "protocols {\n  opensearch { idle_timeout 1s; }\n}".into(),
            extra_entrypoints: extra,
        },
    });
    cluster.wait_ready(idx);
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], search_port));
    let mut stream = TcpStream::connect(addr).expect("opensearch connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("read timeout");
    let req = "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic ZGVtbzpkZW1v\r\nConnection: keep-alive\r\n\r\n";
    stream.write_all(req.as_bytes()).expect("opensearch handshake");
    let mut raw = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        let n = stream.read(&mut buf).expect("opensearch response");
        if n == 0 {
            panic!("OpenSearch closed before completing first response");
        }
        raw.extend_from_slice(&buf[..n]);
        if raw.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    std::thread::sleep(Duration::from_millis(2500));
    assert_idle_eof(&mut stream, "OpenSearch idle");
}

#[test]
fn opensearch_idle_dribble_closes_on_idle() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let search_port = support::cluster::free_port();
    let extra = format!(
        "entrypoint opensearch {{ address 127.0.0.1; port {search_port}; handler elasticsearch; plaintext; }}\n"
    );
    let root = tempfile::tempdir().expect("tempdir");
    kill_stray_daemons_for_cluster_root(root.path());
    let mut cluster = Cluster::create(root.path());
    let idx = cluster.spawn(&NodePlan {
        name: "os-dribble".into(),
        az: "a".into(),
        bootstrap: true,
        seed: None,
        join_token: None,
        production_profile: false,
        transport: TransportLabOptions::default(),
        limit_lab: ProtocolLimitLabOptions {
            protocols_snippet: "protocols {\n  opensearch { idle_timeout 1s; }\n}".into(),
            extra_entrypoints: extra,
        },
    });
    cluster.wait_ready(idx);
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], search_port));
    let mut stream = TcpStream::connect(addr).expect("opensearch connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("read timeout");
    let req = "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic ZGVtbzpkZW1v\r\nConnection: keep-alive\r\n\r\n";
    stream.write_all(req.as_bytes()).expect("opensearch handshake");
    let mut raw = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        let n = stream.read(&mut buf).expect("opensearch response");
        if n == 0 {
            panic!("OpenSearch closed before completing first response");
        }
        raw.extend_from_slice(&buf[..n]);
        if raw.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("opensearch dribble read timeout");
    let dribble_until = Instant::now() + Duration::from_millis(2500);
    dribble_tail(
        &mut stream,
        b"GET /_cat/indices HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic ZGVtbzpkZW1v\r\nConnection: keep-alive\r\n",
        dribble_until,
    );
    read_expect_idle_close(&mut stream, "OpenSearch post-handshake dribble idle");
}

#[test]
fn opensearch_configured_body_cap_returns_413() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let search_port = support::cluster::free_port();
    let extra = format!(
        "entrypoint opensearch {{ address 127.0.0.1; port {search_port}; handler elasticsearch; plaintext; }}\n"
    );
    let root = tempfile::tempdir().expect("tempdir");
    kill_stray_daemons_for_cluster_root(root.path());
    let mut cluster = Cluster::create(root.path());
    let idx = cluster.spawn(&NodePlan {
        name: "os-body-cap".into(),
        az: "a".into(),
        bootstrap: true,
        seed: None,
        join_token: None,
        production_profile: false,
        transport: TransportLabOptions::default(),
        limit_lab: ProtocolLimitLabOptions {
            protocols_snippet: "protocols {\n  opensearch { max_body_bytes 4KiB; }\n}".into(),
            extra_entrypoints: extra,
        },
    });
    cluster.wait_ready(idx);
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], search_port));

    let plain = vec![b'x'; 4097];
    let mut stream = TcpStream::connect(addr).expect("opensearch connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("read timeout");
    let request = format!(
        "POST /_bulk HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic ZGVtbzpkZW1v\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        plain.len()
    );
    stream.write_all(request.as_bytes()).expect("oversize headers");
    stream.write_all(&plain).expect("oversize body");
    let reply = read_http_response(stream);
    let text = String::from_utf8_lossy(&reply);
    assert!(
        text.contains("413") && text.contains("content_too_long"),
        "plain oversize body must return 413 content_too_long, got {text}"
    );

    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;
    let expanded = vec![b'a'; 5000];
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&expanded).expect("gzip payload");
    let gzip_body = encoder.finish().expect("gzip finish");
    assert!(
        gzip_body.len() < 4096,
        "test needs compressed body under configured 4KiB cap"
    );

    let mut stream = TcpStream::connect(addr).expect("opensearch gzip connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("read timeout");
    let request = format!(
        "POST /_bulk HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic ZGVtbzpkZW1v\r\n\
         Content-Type: application/json\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n",
        gzip_body.len()
    );
    stream
        .write_all(request.as_bytes())
        .expect("gzip oversize headers");
    stream.write_all(&gzip_body).expect("gzip oversize body");
    let reply = read_http_response(stream);
    let text = String::from_utf8_lossy(&reply);
    assert!(
        text.contains("413") && text.contains("content_too_long"),
        "gzip expansion beyond configured cap must return 413 content_too_long, got {text}"
    );
}

#[test]
fn mongodb_fallback_find_first_page_bounded() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, mut cluster) = boot_one("");
    let mongo = cluster.mongodb_addr(0);
    const BATCH: i32 = 5;
    const SEED: usize = 12;
    cluster.create_committed_container("demo", "kv", "kv", &[0]);
    mongodb::seed_binary_documents(mongo, "demo", "kv", SEED, 16).expect("seed kv rows");

    let find = doc! {
        "find": "kv",
        "filter": {},
        "batchSize": BATCH,
    };
    let (rows, batch_sizes, cursor_ids) =
        mongodb::find_walk(mongo, "demo", "kv", find, BATCH).expect("fallback find walk");
    assert_eq!(batch_sizes[0], BATCH as usize, "first batch must equal batchSize");
    assert_ne!(cursor_ids[0], 0, "fallback find must keep a live cursor");
    assert!(
        rows.len() > BATCH as usize,
        "continuation must return more than the first page"
    );
    assert_eq!(rows.len(), SEED, "walk must return every seeded key");
}

#[cfg(feature = "clickhouse")]
#[test]
fn clickhouse_native_idle_close_after_handshake() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let native_port = support::cluster::free_port();
    let extra = format!(
        "entrypoint clickhouse {{ address 127.0.0.1; port {native_port}; handler clickhouse; plaintext; }}\n"
    );
    let root = tempfile::tempdir().expect("tempdir");
    kill_stray_daemons_for_cluster_root(root.path());
    let mut cluster = Cluster::create(root.path());
    let idx = cluster.spawn(&NodePlan {
        name: "ch-native-idle".into(),
        az: "a".into(),
        bootstrap: true,
        seed: None,
        join_token: None,
        production_profile: false,
        transport: TransportLabOptions::default(),
        limit_lab: ProtocolLimitLabOptions {
            protocols_snippet: "protocols {\n  clickhouse { idle_timeout 1s; }\n}".into(),
            extra_entrypoints: extra,
        },
    });
    cluster.wait_ready(idx);
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], native_port));
    let mut stream = TcpStream::connect(addr).expect("clickhouse native connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("read timeout");
    fn write_var_uint(out: &mut Vec<u8>, mut value: u64) {
        loop {
            let mut byte = (value & 0x7f) as u8;
            value >>= 7;
            if value != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if value == 0 {
                break;
            }
        }
    }
    fn write_str(out: &mut Vec<u8>, s: &str) {
        write_var_uint(out, s.len() as u64);
        out.extend_from_slice(s.as_bytes());
    }
    let mut hello = Vec::new();
    write_var_uint(&mut hello, 0);
    write_str(&mut hello, "click");
    for version in [24u64, 8, 54460, 1] {
        write_var_uint(&mut hello, version);
    }
    write_str(&mut hello, "demo");
    write_str(&mut hello, "demo");
    write_str(&mut hello, "demo");
    stream.write_all(&hello).expect("clickhouse hello");
    let mut buf = [0u8; 256];
    let n = stream.read(&mut buf).expect("clickhouse hello reply");
    assert!(n > 0 && buf[0] == 0, "ClickHouse native Hello refused: {:?}", &buf[..n]);
    std::thread::sleep(Duration::from_millis(2500));
    assert_idle_eof(&mut stream, "ClickHouse native idle");
}

#[cfg(feature = "clickhouse")]
#[test]
fn clickhouse_native_idle_dribble_closes_on_idle() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let native_port = support::cluster::free_port();
    let extra = format!(
        "entrypoint clickhouse {{ address 127.0.0.1; port {native_port}; handler clickhouse; plaintext; }}\n"
    );
    let root = tempfile::tempdir().expect("tempdir");
    kill_stray_daemons_for_cluster_root(root.path());
    let mut cluster = Cluster::create(root.path());
    let idx = cluster.spawn(&NodePlan {
        name: "ch-native-dribble".into(),
        az: "a".into(),
        bootstrap: true,
        seed: None,
        join_token: None,
        production_profile: false,
        transport: TransportLabOptions::default(),
        limit_lab: ProtocolLimitLabOptions {
            protocols_snippet: "protocols {\n  clickhouse { idle_timeout 1s; }\n}".into(),
            extra_entrypoints: extra,
        },
    });
    cluster.wait_ready(idx);
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], native_port));
    let mut stream = TcpStream::connect(addr).expect("clickhouse native connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("read timeout");
    fn write_var_uint(out: &mut Vec<u8>, mut value: u64) {
        loop {
            let mut byte = (value & 0x7f) as u8;
            value >>= 7;
            if value != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if value == 0 {
                break;
            }
        }
    }
    fn write_str(out: &mut Vec<u8>, s: &str) {
        write_var_uint(out, s.len() as u64);
        out.extend_from_slice(s.as_bytes());
    }
    let mut hello = Vec::new();
    write_var_uint(&mut hello, 0);
    write_str(&mut hello, "click");
    for version in [24u64, 8, 54460, 1] {
        write_var_uint(&mut hello, version);
    }
    write_str(&mut hello, "demo");
    write_str(&mut hello, "demo");
    write_str(&mut hello, "demo");
    stream.write_all(&hello).expect("clickhouse hello");
    let mut buf = [0u8; 256];
    let n = stream.read(&mut buf).expect("clickhouse hello reply");
    assert!(n > 0 && buf[0] == 0, "ClickHouse native Hello refused: {:?}", &buf[..n]);
    let mut query = Vec::new();
    write_var_uint(&mut query, 1);
    write_str(&mut query, "SELECT 1");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("ch native dribble read timeout");
    let dribble_until = Instant::now() + Duration::from_millis(2500);
    dribble_tail(&mut stream, &query, dribble_until);
    read_expect_idle_close(&mut stream, "ClickHouse native post-Hello query dribble idle");
}

#[test]
fn webdav_propfind_listing_is_bounded() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("protocols {\n  webdav { propfind_cap 3; }\n}");
    let addr = cluster.webdav_addr(0);
    let mkcol = support::s3::http_roundtrip(
        addr,
        "MKCOL /boundlist HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic ZGVtbzpkZW1v\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        b"",
    )
    .expect("mkcol");
    assert!(
        (200..300).contains(&mkcol.status) || mkcol.status == 201,
        "MKCOL: {}",
        mkcol.status
    );
    for i in 0..8 {
        let body = b"x";
        let put = support::webdav::put_resource(addr, &format!("boundlist/f{i}"), body, "one")
            .expect("put");
        assert!(
            (200..300).contains(&put.status),
            "PUT f{i}: {}",
            put.status
        );
    }
    let pid = cluster.daemon_pid(0);
    let rss_before = process_rss_kib(pid).expect("rss before propfind");
    let propfind = support::s3::http_roundtrip(
        addr,
        "PROPFIND /boundlist HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic ZGVtbzpkZW1v\r\nDepth: infinity\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        b"",
    )
    .expect("propfind");
    let text = String::from_utf8_lossy(propfind.body());
    assert_eq!(
        propfind.status, 403,
        "over-cap PROPFIND must refuse without a partial tree: {} {text}",
        propfind.status
    );
    assert!(
        text.contains("propfind-finite-depth"),
        "refusal must name propfind-finite-depth: {text}"
    );
    assert!(
        !text.contains("multistatus"),
        "over-cap PROPFIND must not emit a partial tree: {text}"
    );
    let rss_after = process_rss_kib(pid).expect("rss after propfind");
    let delta = rss_after.saturating_sub(rss_before);
    assert!(
        delta < 32 * 1024,
        "PROPFIND listing RSS grew by {delta} KiB; listing must stay bounded"
    );
}

/// `031` T129 / US7: payloads at the documented `015` maxima succeed with
/// provisioned credentials on a production-profile daemon using default caps.
#[test]
fn production_profile_payloads_at_015_maxima() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let root = tempfile::tempdir().expect("tempdir");
    kill_stray_daemons_for_cluster_root(root.path());
    let mut cluster = Cluster::create(root.path());
    let idx = cluster.spawn(&NodePlan {
        name: "prod-015".into(),
        az: "a".into(),
        bootstrap: true,
        seed: None,
        join_token: None,
        production_profile: true,
        transport: lab_transport_for_production_profile(true),
        limit_lab: ProtocolLimitLabOptions::default(),
    });
    cluster.wait_ready(idx);
    cluster.create_committed_container("demo", "redis", "kv", &[0]);
    cluster.create_committed_container("demo", "obj", "object_collection", &[0]);
    let admin = cluster.admin(0);
    admin.provision_tenant_principal_via_admin("tenant015", "s3cret-015", "demo");
    let token = cluster.admin_token().to_string();
    let created = admin.post_with_bearer(
        "/v1/access-keys",
        &token,
        &serde_json::to_vec(&serde_json::json!({
            "login": "tenant015",
            "namespace": "demo",
            "access_key_id": "AKIA015MAX",
            "secret": "max-s3-secret",
        }))
        .expect("key json"),
    );
    assert!(
        (200..300).contains(&created.status),
        "create 015 access key → {} {}",
        created.status,
        created.text()
    );

    const MAX_VALUE: usize = 16 * 1024 * 1024;
    const MAX_KEY: usize = 1024;
    let key = "k".repeat(MAX_KEY);
    let value = "v".repeat(MAX_VALUE);
    support::redis::wait_auth_only(
        cluster.redis_addr(0),
        "tenant015",
        "s3cret-015",
        Duration::from_secs(30),
    )
    .expect("015 redis auth");
    support::redis::set_with_user_and_quorum(
        cluster.redis_addr(0),
        "tenant015",
        "s3cret-015",
        &key,
        &value,
        Some("one"),
    )
    .expect("Redis SET at 015 max_key and max_value");
    let got = support::redis::get_with_user(
        cluster.redis_addr(0),
        "tenant015",
        "s3cret-015",
        &key,
    )
    .expect("Redis GET at 015 maxima");
    assert_eq!(got.as_deref().map(str::len), Some(MAX_VALUE));

    let body = vec![b'x'; MAX_VALUE];
    let put = s3::signed_put_object(
        cluster.s3_addr(0),
        "obj",
        "max-015",
        &body,
        "AKIA015MAX",
        "max-s3-secret",
    )
    .expect("S3 PUT at 015 max_value");
    assert!(
        (200..300).contains(&put.status),
        "S3 PUT at 16 MiB must succeed under default caps: {} {}",
        put.status,
        String::from_utf8_lossy(put.body())
    );

    let wd = support::webdav::basic_put_provisioned(
        cluster.webdav_addr(0),
        "tenant015",
        "s3cret-015",
        "obj/max-015-wd",
        &body,
    )
    .expect("WebDAV PUT at 015 max_value");
    assert!(
        (200..300).contains(&wd.status),
        "WebDAV PUT at 16 MiB must succeed under default caps: {} {}",
        wd.status,
        String::from_utf8_lossy(wd.body())
    );

    let mut pg = support::postgresql::PgClient::connect_as(
        cluster.postgresql_addr(0),
        "tenant015",
        "s3cret-015",
        "demo",
    )
    .expect("015 PostgreSQL auth");
    const MAX_QUERY_TEXT: usize = 1024 * 1024;
    let select_prefix = "SELECT octet_length('x')/*";
    let select_suffix = "*/";
    let pad_len = MAX_QUERY_TEXT.saturating_sub(select_prefix.len() + select_suffix.len());
    let select_sql = format!("{select_prefix}{}{select_suffix}", " ".repeat(pad_len));
    assert_eq!(
        select_sql.len(),
        MAX_QUERY_TEXT,
        "SELECT SQL must sit exactly at the 015 max_query_text maximum"
    );
    let got = pg
        .query(&select_sql)
        .expect("PostgreSQL SELECT at 015 max_query_text");
    assert!(
        got.error.is_none(),
        "PostgreSQL query at 1 MiB query text must succeed under default caps: {}",
        got.error_text()
    );
    let len_cell = got
        .rows
        .first()
        .and_then(|row| row.first())
        .and_then(|cell| cell.as_deref())
        .expect("length cell");
    assert_eq!(
        len_cell.parse::<usize>().expect("length parse"),
        1,
        "PostgreSQL must execute a query at the 015 max_query_text boundary"
    );
}

fn limits_base64_basic(user: &str, password: &str) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let raw = format!("{user}:{password}");
    let bytes = raw.as_bytes();
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 63) as usize] as char);
        out.push(TABLE[((triple >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(feature = "clickhouse")]
fn clickhouse_http_request_production(
    addr: std::net::SocketAddr,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> std::io::Result<(u16, String)> {
    let mut stream =
        TcpStream::connect_timeout(&addr, Duration::from_secs(30))?;
    stream.set_read_timeout(Some(Duration::from_secs(60)))?;
    stream.set_write_timeout(Some(Duration::from_secs(60)))?;
    let mut head = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (key, value) in headers {
        head.push_str(&format!("{key}: {value}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()?;
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let text = String::from_utf8_lossy(&raw).into_owned();
    let status = text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    Ok((status, text))
}

#[cfg(feature = "clickhouse")]
#[test]
fn production_profile_clickhouse_http_payload_at_015_max_value() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let root = tempfile::tempdir().expect("tempdir");
    kill_stray_daemons_for_cluster_root(root.path());
    let http_port = free_port();
    let extra = format!(
        "entrypoint clickhouse-http {{ address 127.0.0.1; port {http_port}; handler clickhouse-http; plaintext; }}\n"
    );
    let mut cluster = Cluster::create(root.path());
    let idx = cluster.spawn(&NodePlan {
        name: "prod-015-ch".into(),
        az: "a".into(),
        bootstrap: true,
        seed: None,
        join_token: None,
        production_profile: true,
        transport: lab_transport_for_production_profile(true),
        limit_lab: ProtocolLimitLabOptions {
            extra_entrypoints: extra,
            ..ProtocolLimitLabOptions::default()
        },
    });
    cluster.wait_ready(idx);
    let admin = cluster.admin(0);
    admin.provision_tenant_principal_via_admin("tenant015", "s3cret-015", "demo");
    const MAX_QUERY_TEXT: usize = 1024 * 1024;
    let mut body = Vec::with_capacity(MAX_QUERY_TEXT);
    body.extend_from_slice(b"SELECT count() FROM system.one/*");
    body.resize(MAX_QUERY_TEXT - 2, b' ');
    body.extend_from_slice(b"*/");
    assert_eq!(
        body.len(),
        MAX_QUERY_TEXT,
        "ClickHouse HTTP SQL body at 015 max_query_text"
    );
    let basic = format!("Basic {}", limits_base64_basic("tenant015", "s3cret-015"));
    let http_addr = std::net::SocketAddr::from(([127, 0, 0, 1], http_port));
    let (status, text) = clickhouse_http_request_production(
        http_addr,
        "/?database=demo",
        &[
            ("Authorization", basic.as_str()),
            ("Content-Type", "text/plain"),
        ],
        &body,
    )
    .expect("ClickHouse HTTP POST at 015 max_value");
    assert!(
        (200..300).contains(&status),
        "ClickHouse HTTP SQL body at 1 MiB must succeed under default caps: {status} {text}"
    );
}

#[test]
fn cassandra_configured_frame_cap_returns_protocol_error() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let (_root, cluster) = boot_one("protocols {\n  cassandra { max_frame_bytes 4KiB; }\n}");
    let mut client = CqlClient::connect(cluster.cassandra_addr(0)).expect("cassandra handshake");
    let mut stream = client.into_stream();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    let mut header = vec![0x04, 0x00, 0x00, 0x00, 0x07];
    header.extend_from_slice(&8000u32.to_be_bytes());
    stream.write_all(&header).expect("oversize cassandra header");
    stream.write_all(&vec![0u8; 5000]).expect("oversize cassandra body");
    let mut reply = Vec::new();
    let mut buf = [0u8; 256];
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                reply.extend_from_slice(&buf[..n]);
                if reply.len() >= 9 {
                    break;
                }
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                if Instant::now() > deadline {
                    panic!("no CQL protocol error before timeout");
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => panic!("cassandra oversize read: {e}"),
        }
    }
    assert!(
        reply.len() >= 9 && reply[4] == 0x00,
        "configured Cassandra cap must return a CQL ERROR frame, got {reply:?}"
    );
}

#[cfg(feature = "clickhouse")]
#[test]
fn clickhouse_native_oversize_returns_exception() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let native_port = support::cluster::free_port();
    let extra = format!(
        "entrypoint clickhouse {{ address 127.0.0.1; port {native_port}; handler clickhouse; plaintext; }}\n"
    );
    let root = tempfile::tempdir().expect("tempdir");
    kill_stray_daemons_for_cluster_root(root.path());
    let mut cluster = Cluster::create(root.path());
    let idx = cluster.spawn(&NodePlan {
        name: "ch-native-cap".into(),
        az: "a".into(),
        bootstrap: true,
        seed: None,
        join_token: None,
        production_profile: false,
        transport: TransportLabOptions::default(),
        limit_lab: ProtocolLimitLabOptions {
            protocols_snippet: "protocols {\n  clickhouse { max_body_bytes 4KiB; }\n}".into(),
            extra_entrypoints: extra,
        },
    });
    cluster.wait_ready(idx);
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], native_port));
    let mut stream = TcpStream::connect(addr).expect("clickhouse native connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    fn write_var_uint(out: &mut Vec<u8>, mut value: u64) {
        loop {
            let mut byte = (value & 0x7f) as u8;
            value >>= 7;
            if value != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if value == 0 {
                break;
            }
        }
    }
    fn write_str(out: &mut Vec<u8>, s: &str) {
        write_var_uint(out, s.len() as u64);
        out.extend_from_slice(s.as_bytes());
    }
    let mut hello = Vec::new();
    write_var_uint(&mut hello, 0);
    write_str(&mut hello, "click");
    for version in [24u64, 8, 54460, 1] {
        write_var_uint(&mut hello, version);
    }
    write_str(&mut hello, "demo");
    write_str(&mut hello, "demo");
    write_str(&mut hello, "demo");
    stream.write_all(&hello).expect("clickhouse hello");
    let mut hello_reply = [0u8; 256];
    let n = stream.read(&mut hello_reply).expect("hello reply");
    assert!(n > 0 && hello_reply[0] == 0, "ClickHouse native Hello refused");
    let mut query = Vec::new();
    write_var_uint(&mut query, 1);
    write_str(&mut query, &"x".repeat(10_000));
    stream.write_all(&query).expect("oversize native query");
    stream.write_all(&vec![b'y'; 5000]).ok();
    let mut reply = Vec::new();
    let mut buf = [0u8; 512];
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => reply.extend_from_slice(&buf[..n]),
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                if Instant::now() > deadline {
                    break;
                }
            }
            Err(_) => break,
        }
        if String::from_utf8_lossy(&reply).contains("protocol limit exceeded") {
            break;
        }
    }
    let text = String::from_utf8_lossy(&reply);
    assert!(
        text.contains("protocol limit exceeded"),
        "ClickHouse native oversize must emit a native exception, got {text:?}"
    );
}

#[cfg(feature = "clickhouse")]
#[test]
fn clickhouse_http_idle_close_before_first_request() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let http_port = support::cluster::free_port();
    let extra = format!(
        "entrypoint clickhouse-http {{ address 127.0.0.1; port {http_port}; handler clickhouse-http; plaintext; }}\n"
    );
    let root = tempfile::tempdir().expect("tempdir");
    let mut cluster = Cluster::create(root.path());
    let idx = cluster.spawn(&NodePlan {
        name: "ch-http-idle-first".into(),
        az: "a".into(),
        bootstrap: true,
        seed: None,
        join_token: None,
        production_profile: false,
        transport: TransportLabOptions::default(),
        limit_lab: ProtocolLimitLabOptions {
            protocols_snippet: "protocols {\n  clickhouse { idle_timeout 1s; }\n}".into(),
            extra_entrypoints: extra,
        },
    });
    cluster.wait_ready(idx);
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], http_port));
    let mut stream = TcpStream::connect(addr).expect("ch http connect");
    stream
        .write_all(b"GET /?query=SELECT%201 HTTP/1.1\r\nHost: 127.0.0.1\r\n")
        .expect("partial first request");
    std::thread::sleep(Duration::from_millis(2500));
    assert_idle_eof(&mut stream, "ClickHouse HTTP idle before first request");
}

#[cfg(feature = "clickhouse")]
#[test]
fn clickhouse_native_hello_idle_close() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let native_port = support::cluster::free_port();
    let extra = format!(
        "entrypoint clickhouse {{ address 127.0.0.1; port {native_port}; handler clickhouse; plaintext; }}\n"
    );
    let root = tempfile::tempdir().expect("tempdir");
    kill_stray_daemons_for_cluster_root(root.path());
    let mut cluster = Cluster::create(root.path());
    let idx = cluster.spawn(&NodePlan {
        name: "ch-native-hello-idle".into(),
        az: "a".into(),
        bootstrap: true,
        seed: None,
        join_token: None,
        production_profile: false,
        transport: TransportLabOptions::default(),
        limit_lab: ProtocolLimitLabOptions {
            protocols_snippet: "protocols {\n  clickhouse { idle_timeout 1s; }\n}".into(),
            extra_entrypoints: extra,
        },
    });
    cluster.wait_ready(idx);
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], native_port));
    let mut stream = TcpStream::connect(addr).expect("clickhouse native connect");
    stream
        .write_all(&[0, 5, b'c', b'l', b'i', b'c', b'k'])
        .expect("partial hello");
    std::thread::sleep(Duration::from_millis(2500));
    assert_idle_eof(&mut stream, "ClickHouse native Hello idle");
}

#[cfg(feature = "clickhouse")]
#[test]
fn clickhouse_native_hello_dribble_closes_on_idle() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let native_port = support::cluster::free_port();
    let extra = format!(
        "entrypoint clickhouse {{ address 127.0.0.1; port {native_port}; handler clickhouse; plaintext; }}\n"
    );
    let root = tempfile::tempdir().expect("tempdir");
    kill_stray_daemons_for_cluster_root(root.path());
    let mut cluster = Cluster::create(root.path());
    let idx = cluster.spawn(&NodePlan {
        name: "ch-native-hello-dribble".into(),
        az: "a".into(),
        bootstrap: true,
        seed: None,
        join_token: None,
        production_profile: false,
        transport: TransportLabOptions::default(),
        limit_lab: ProtocolLimitLabOptions {
            protocols_snippet: "protocols {\n  clickhouse { idle_timeout 1s; }\n}".into(),
            extra_entrypoints: extra,
        },
    });
    cluster.wait_ready(idx);
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], native_port));
    let mut stream = TcpStream::connect(addr).expect("clickhouse native dribble connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("ch hello dribble read timeout");
    stream
        .write_all(&[0, 5, b'c', b'l', b'i', b'c', b'k'])
        .expect("clickhouse hello signature prefix");
    let dribble_until = Instant::now() + Duration::from_millis(2500);
    let mut last_send = Instant::now();
    while Instant::now() < dribble_until {
        if last_send.elapsed() >= Duration::from_millis(400) {
            match stream.write_all(&[0x80]) {
                Ok(()) => last_send = Instant::now(),
                Err(_) => break,
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    read_expect_idle_close(&mut stream, "ClickHouse native Hello dribble idle");
}

#[test]
fn prometheus_configured_request_cap_returns_413() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let root = tempfile::tempdir().expect("tempdir");
    kill_stray_daemons_for_cluster_root(root.path());
    let mut cluster = Cluster::create(root.path());
    let prom_port = free_port();
    let idx = cluster.spawn(&NodePlan {
        name: "prom-cap".into(),
        az: "a".into(),
        bootstrap: true,
        seed: None,
        join_token: None,
        production_profile: false,
        transport: TransportLabOptions::default(),
        limit_lab: ProtocolLimitLabOptions {
            protocols_snippet: "namespace demo { }\nprotocols {\n  prometheus {\n    max_request_bytes 4KiB;\n    idle_timeout 1s;\n    routing { default_container \"metrics\"; }\n  }\n}\n".into(),
            extra_entrypoints: format!(
                "entrypoint prometheus {{ address 127.0.0.1; port {prom_port}; handler prometheus; plaintext; }}\n"
            ),
        },
    });
    cluster.wait_ready(idx);
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], prom_port));
    let mut stream = TcpStream::connect(addr).expect("prometheus connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    let body = vec![b'x'; 4097];
    let request = format!(
        "POST /api/v1/write HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(request.as_bytes()).expect("prometheus headers");
    stream.write_all(&body).expect("prometheus body");
    let reply = read_http_response(stream);
    let text = String::from_utf8_lossy(&reply);
    assert!(
        text.contains("413"),
        "configured Prometheus cap must return 413, got {text}"
    );
}

#[test]
fn prometheus_idle_close_after_handshake() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let root = tempfile::tempdir().expect("tempdir");
    kill_stray_daemons_for_cluster_root(root.path());
    let mut cluster = Cluster::create(root.path());
    let prom_port = free_port();
    let spawn_snippet = format!(
        "namespace demo {{ }}\nprotocols {{\n  prometheus {{\n    idle_timeout 1s;\n    routing {{ default_container \"metrics\"; }}\n  }}\n}}\n"
    );
    let extra_entrypoints = format!(
        "entrypoint prometheus {{ address 127.0.0.1; port {prom_port}; handler prometheus; plaintext; }}\n"
    );
    let idx = cluster.spawn(&NodePlan {
        name: "prom-idle".into(),
        az: "a".into(),
        bootstrap: true,
        seed: None,
        join_token: None,
        production_profile: false,
        transport: TransportLabOptions::default(),
        limit_lab: ProtocolLimitLabOptions {
            protocols_snippet: spawn_snippet,
            extra_entrypoints,
        },
    });
    cluster.wait_ready(idx);
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], prom_port));

    {
        let mut stream = TcpStream::connect(addr).expect("prometheus partial connect");
        stream
            .write_all(b"GET /api/v1/query?query=1 HTTP/1.1\r\nHost: 127.0.0.1\r\n")
            .expect("partial prometheus request");
        std::thread::sleep(Duration::from_millis(2500));
        assert_idle_eof(&mut stream, "Prometheus partial request idle");
    }

    let mut stream = TcpStream::connect(addr).expect("prometheus keep-alive connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("read timeout");
    let request = "GET /api/v1/query?query=1 HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: keep-alive\r\n\r\n";
    stream.write_all(request.as_bytes()).expect("prometheus request");
    let mut raw = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        let n = stream.read(&mut buf).expect("prometheus response");
        if n == 0 {
            panic!("Prometheus closed before completing first response");
        }
        raw.extend_from_slice(&buf[..n]);
        if raw.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    std::thread::sleep(Duration::from_millis(2500));
    assert_idle_eof(&mut stream, "Prometheus keep-alive idle");
}

#[test]
fn prometheus_idle_dribble_closes_on_idle() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let root = tempfile::tempdir().expect("tempdir");
    kill_stray_daemons_for_cluster_root(root.path());
    let mut cluster = Cluster::create(root.path());
    let prom_port = free_port();
    let spawn_snippet = format!(
        "namespace demo {{ }}\nprotocols {{\n  prometheus {{\n    idle_timeout 1s;\n    routing {{ default_container \"metrics\"; }}\n  }}\n}}\n"
    );
    let extra_entrypoints = format!(
        "entrypoint prometheus {{ address 127.0.0.1; port {prom_port}; handler prometheus; plaintext; }}\n"
    );
    let idx = cluster.spawn(&NodePlan {
        name: "prom-dribble".into(),
        az: "a".into(),
        bootstrap: true,
        seed: None,
        join_token: None,
        production_profile: false,
        transport: TransportLabOptions::default(),
        limit_lab: ProtocolLimitLabOptions {
            protocols_snippet: spawn_snippet,
            extra_entrypoints,
        },
    });
    cluster.wait_ready(idx);
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], prom_port));
    let mut stream = TcpStream::connect(addr).expect("prometheus keep-alive connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("read timeout");
    let request = "GET /api/v1/query?query=1 HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: keep-alive\r\n\r\n";
    stream.write_all(request.as_bytes()).expect("prometheus request");
    let mut raw = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        let n = stream.read(&mut buf).expect("prometheus response");
        if n == 0 {
            panic!("Prometheus closed before completing first response");
        }
        raw.extend_from_slice(&buf[..n]);
        if raw.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("prometheus dribble read timeout");
    let dribble_until = Instant::now() + Duration::from_millis(2500);
    dribble_tail(
        &mut stream,
        b"GET /api/v1/query?query=2 HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: keep-alive\r\n",
        dribble_until,
    );
    read_expect_idle_close(&mut stream, "Prometheus post-handshake dribble idle");
}