//! 022 T052 [US7] — WebDAV transport / boundary / limits (Suite A).
//!
//! Live HTTP against the real `WebDavHandler` over one namespace-bound demo
//! credential: HTTP/1.1 keep-alive, the documented non-declared HTTP/2 fallback,
//! `Range` (`206`/`416`), conditionals (`If-Match`/`If-None-Match`/
//! `If-Modified-Since`/`If-Unmodified-Since`), `Expect: 100-continue`, chunked
//! bodies, `Content-MD5` mismatch refused before publish, a conflicting
//! `Content-Length`, the 1 s request-line guard, percent-encoding/Unicode
//! round-trip, and the timeout → `504` + `X-SpaceStorage-Error: timeout` mapping
//! that reuses the `019` S3 error channel (FR-012/060–066; [contracts/suite-a.md]).
//!
//! `[contracts/suite-a.md]` requirement 8: unit tests in `handler-webdav` are
//! supplements, **never** substitutes — every case here is live HTTP.

mod support;

use support::webdav_live::{
    demo_basic_header, sha256_record_and_verify, Response, WebDavLab,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// One request on a fresh connection, always authenticated as the demo
/// namespace-bound credential (bodies are UTF-8 in these cases).
async fn call(
    lab: &WebDavLab,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Response {
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\n");
    req.push_str(demo_basic_header());
    req.push_str("\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    req.push_str(std::str::from_utf8(body).expect("utf-8 body"));
    lab.request(&req).await
}

fn md5_base64(data: &[u8]) -> String {
    use md5::{Digest as _, Md5};
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let raw = Md5::digest(data);
    let mut out = String::new();
    for chunk in raw.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[tokio::test]
async fn keep_alive_serves_sequential_requests() {
    let lab = support::webdav_live::boot_webdav("demo").await;
    let mut client = lab.client().await;

    let opts = client
        .send(&format!(
            "OPTIONS / HTTP/1.1\r\nHost: localhost\r\n{}\r\nContent-Length: 0\r\n\r\n",
            demo_basic_header()
        ))
        .await;
    assert_eq!(opts.status, 200, "first keep-alive request");

    let mk = client
        .send(&format!(
            "MKCOL /kal HTTP/1.1\r\nHost: localhost\r\n{}\r\nContent-Length: 0\r\n\r\n",
            demo_basic_header()
        ))
        .await;
    assert_eq!(mk.status, 201, "second keep-alive request");

    let put = client
        .send(&format!(
            "PUT /kal/one HTTP/1.1\r\nHost: localhost\r\n{}\r\nContent-Length: 3\r\n\r\nabc",
            demo_basic_header()
        ))
        .await;
    assert_eq!(put.status, 201, "third keep-alive request");

    let get = client
        .send(&format!(
            "GET /kal/one HTTP/1.1\r\nHost: localhost\r\n{}\r\nContent-Length: 0\r\n\r\n",
            demo_basic_header()
        ))
        .await;
    assert_eq!(get.status, 200, "fourth keep-alive request");
    assert_eq!(get.body, b"abc", "keep-alive GET body");

    lab.stop();
}

#[tokio::test]
async fn http2_preface_is_refused_not_upgraded() {
    let lab = support::webdav_live::boot_webdav("demo").await;

    // The cleartext HTTP/2 connection preface on a plaintext HTTP/1.1
    // entrypoint: refused, never silently upgraded (R3; FR-060).
    let resp = lab.request("PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n").await;
    assert_eq!(resp.status, 400, "h2 preface must be refused with 400");
    assert_ne!(resp.status, 101, "must not switch protocols");
    assert_eq!(
        resp.header("x-spacestorage-capability"),
        Some("http2-not-declared"),
        "refusal names the un-declared capability: {}",
        resp.headers_text()
    );
    assert!(
        resp.text().contains("not served"),
        "refusal body names the entrypoint decision: {}",
        resp.text()
    );

    lab.stop();
}

#[tokio::test]
async fn range_partial_content_and_unsatisfiable() {
    let lab = support::webdav_live::boot_webdav("demo").await;

    let body = b"abcdefghij";
    assert_eq!(
        call(&lab, "MKCOL", "/rng", &[], b"").await.status,
        201
    );
    assert_eq!(
        call(&lab, "PUT", "/rng/o", &[("Content-Type", "text/plain")], body)
            .await
            .status,
        201
    );

    let full = call(&lab, "GET", "/rng/o", &[], b"").await;
    assert_eq!(full.status, 200);
    sha256_record_and_verify(body, &full.body);

    let part = call(&lab, "GET", "/rng/o", &[("Range", "bytes=0-3")], b"").await;
    assert_eq!(part.status, 206, "satisfiable range: {}", part.reason);
    assert_eq!(part.body, b"abcd", "partial content bytes");
    assert_eq!(
        part.header("content-range"),
        Some("bytes 0-3/10"),
        "Content-Range header"
    );

    let head = call(&lab, "HEAD", "/rng/o", &[("Range", "bytes=4-9")], b"").await;
    // RFC 7233 §3.1: a server MUST ignore `Range` for methods other than GET, so
    // HEAD stays a full `200`; the reused S3 modifier path reflects the requested
    // window in `Content-Range`/`Content-Length` without a `206`.
    assert_eq!(head.status, 200, "HEAD ignores Range for the status");
    assert_eq!(head.header("content-length"), Some("6"));

    let bad = call(&lab, "GET", "/rng/o", &[("Range", "bytes=50-60")], b"").await;
    assert_eq!(bad.status, 416, "unsatisfiable range: {}", bad.reason);

    lab.stop();
}

#[tokio::test]
async fn conditionals_get_and_head() {
    let lab = support::webdav_live::boot_webdav("demo").await;
    let body = b"conditional-body";
    assert_eq!(call(&lab, "MKCOL", "/cond", &[], b"").await.status, 201);
    assert_eq!(
        call(&lab, "PUT", "/cond/o", &[], body).await.status,
        201
    );

    let head = call(&lab, "HEAD", "/cond/o", &[], b"").await;
    assert_eq!(head.status, 200);
    let etag = head.header("etag").expect("etag").to_string();

    let match_ok = call(&lab, "GET", "/cond/o", &[("If-Match", &etag)], b"").await;
    assert_eq!(match_ok.status, 200, "If-Match hit");
    sha256_record_and_verify(body, &match_ok.body);

    let match_miss = call(&lab, "GET", "/cond/o", &[("If-Match", "\"nope\"")], b"").await;
    assert_eq!(match_miss.status, 412, "If-Match miss: {}", match_miss.reason);

    let none_match = call(&lab, "GET", "/cond/o", &[("If-None-Match", &etag)], b"").await;
    assert_eq!(none_match.status, 304, "If-None-Match hit");

    let unmodified_bad = call(
        &lab,
        "GET",
        "/cond/o",
        &[("If-Unmodified-Since", "Thu, 01 Jan 1970 00:00:00 GMT")],
        b"",
    )
    .await;
    assert_eq!(
        unmodified_bad.status, 412,
        "If-Unmodified-Since failure: {}",
        unmodified_bad.reason
    );

    let modified_future = call(
        &lab,
        "GET",
        "/cond/o",
        &[("If-Modified-Since", "Wed, 01 Jan 2099 00:00:00 GMT")],
        b"",
    )
    .await;
    assert_eq!(modified_future.status, 304, "If-Modified-Since hit");

    let modified_past = call(
        &lab,
        "GET",
        "/cond/o",
        &[("If-Modified-Since", "Thu, 01 Jan 1970 00:00:00 GMT")],
        b"",
    )
    .await;
    assert_eq!(modified_past.status, 200, "If-Modified-Since miss");

    lab.stop();
}

#[tokio::test]
async fn expect_100_continue_then_put() {
    let lab = support::webdav_live::boot_webdav("demo").await;
    assert_eq!(call(&lab, "MKCOL", "/exp", &[], b"").await.status, 201);

    let mut client = lab.client().await;
    let interim = client
        .send(&format!(
            "PUT /exp/o HTTP/1.1\r\nHost: localhost\r\n{}\r\nContent-Type: text/plain\r\nContent-Length: 5\r\nExpect: 100-continue\r\n\r\n",
            demo_basic_header()
        ))
        .await;
    assert_eq!(interim.status, 100, "interim 100 Continue expected");

    // The body follows the interim response on the same connection.
    let final_resp = client.send("hello").await;
    assert_eq!(final_resp.status, 201, "PUT after 100-continue: {}", final_resp.reason);

    let got = call(&lab, "GET", "/exp/o", &[], b"").await;
    assert_eq!(got.status, 200);
    sha256_record_and_verify(b"hello", &got.body);

    lab.stop();
}

#[tokio::test]
async fn chunked_put_round_trips_with_sha256() {
    let lab = support::webdav_live::boot_webdav("demo").await;
    assert_eq!(call(&lab, "MKCOL", "/chk", &[], b"").await.status, 201);

    let req = format!(
        "PUT /chk/o HTTP/1.1\r\nHost: localhost\r\n{}\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n",
        demo_basic_header()
    );
    let put = lab.request(&req).await;
    assert_eq!(put.status, 201, "chunked PUT: {}", put.reason);

    let got = call(&lab, "GET", "/chk/o", &[], b"").await;
    assert_eq!(got.status, 200);
    sha256_record_and_verify(b"abcde", &got.body);

    lab.stop();
}

#[tokio::test]
async fn content_md5_mismatch_refused_before_publish() {
    let lab = support::webdav_live::boot_webdav("demo").await;
    assert_eq!(call(&lab, "MKCOL", "/md5", &[], b"").await.status, 201);

    let body = b"checksum-body";

    // Correct Content-MD5 is accepted and the bytes round-trip.
    let good = md5_base64(body);
    let ok = call(
        &lab,
        "PUT",
        "/md5/ok",
        &[("Content-MD5", &good)],
        body,
    )
    .await;
    assert_eq!(ok.status, 201, "valid Content-MD5 accepted: {}", ok.reason);
    let got = call(&lab, "GET", "/md5/ok", &[], b"").await;
    assert_eq!(got.status, 200);
    sha256_record_and_verify(body, &got.body);

    // A mismatching Content-MD5 is refused before publish; nothing is stored.
    let bad = call(
        &lab,
        "PUT",
        "/md5/bad",
        &[("Content-MD5", "AAAAAAAAAAAAAAAAAAAAAA==")],
        body,
    )
    .await;
    assert_eq!(bad.status, 400, "mismatched Content-MD5 refused: {}", bad.reason);

    let missing = call(&lab, "GET", "/md5/bad", &[], b"").await;
    assert_eq!(missing.status, 404, "a refused body is never published");

    lab.stop();
}

#[tokio::test]
async fn conflicting_content_length_is_not_accepted() {
    let lab = support::webdav_live::boot_webdav("demo").await;
    assert_eq!(call(&lab, "MKCOL", "/clx", &[], b"").await.status, 201);

    // Declare 100 bytes, send 7, then close the write side: the request fails
    // and the object is never published (FR-065 — never a silent accept or
    // truncation).
    let mut sock = tokio::net::TcpStream::connect(("127.0.0.1", lab.port))
        .await
        .expect("connect");
    let head = format!(
        "PUT /clx/partial HTTP/1.1\r\nHost: localhost\r\n{}\r\nContent-Length: 100\r\n\r\nPARTIAL",
        demo_basic_header()
    );
    sock.write_all(head.as_bytes()).await.unwrap();
    sock.shutdown().await.unwrap();
    drop(sock);

    let missing = call(&lab, "GET", "/clx/partial", &[], b"").await;
    assert_eq!(
        missing.status, 404,
        "a body shorter than its declared length must not be published"
    );

    lab.stop();
}

#[tokio::test]
async fn request_line_1s_guard_refuses_partial_line() {
    let lab = support::webdav_live::boot_webdav("demo").await;

    // A short, incomplete request line never resolves to a signature; after the
    // 1 s handshake guard the entrypoint writes the documented refusal
    // (FR-012; shared `peek_signature` deadline).
    let resp = lab.request("GET ").await;
    assert_eq!(resp.status, 400, "partial request line must be refused");
    assert!(
        resp.text().contains("protocol mismatch"),
        "documented mismatch refusal body: {}",
        resp.text()
    );

    lab.stop();
}

#[tokio::test]
async fn percent_encoding_and_unicode_round_trip() {
    let lab = support::webdav_live::boot_webdav("demo").await;
    assert_eq!(call(&lab, "MKCOL", "/enc", &[], b"").await.status, 201);

    // A key with an encoded space and a Unicode code point.
    let raw_key = "café file.txt";
    let encoded = "/enc/caf%C3%A9%20file.txt";
    let body = b"unicode-body";
    let put = call(&lab, "PUT", encoded, &[("Content-Type", "text/plain")], body).await;
    assert_eq!(put.status, 201, "percent-encoded PUT: {}", put.reason);

    let got = call(&lab, "GET", encoded, &[], b"").await;
    assert_eq!(got.status, 200);
    sha256_record_and_verify(body, &got.body);

    // The listing shows the decoded key (no double encoding).
    let list = call(&lab, "PROPFIND", "/enc", &[("Depth", "1")], b"").await;
    assert_eq!(list.status, 207);
    assert!(
        list.text().contains("café file.txt"),
        "decoded key appears in the listing: {}",
        list.text()
    );
    let _ = raw_key;

    lab.stop();
}

#[tokio::test]
async fn timeout_maps_to_504_with_extension_header() {
    let lab = support::webdav_live::boot_webdav("demo").await;
    assert_eq!(call(&lab, "MKCOL", "/tox", &[], b"").await.status, 201);
    assert_eq!(
        call(&lab, "PUT", "/tox/o", &[], b"body").await.status,
        201
    );

    // A zero-second timeout forces the shared query deadline to expire; the
    // failure maps to `504 Gateway Timeout` carrying the same
    // `X-SpaceStorage-Error: timeout` cause as the `019` S3 path (FR-064).
    let resp = call(
        &lab,
        "GET",
        "/tox/o",
        &[("X-SpaceStorage-Timeout", "0")],
        b"",
    )
    .await;
    assert_eq!(
        resp.status, 504,
        "expired timeout must be 504: {}",
        resp.reason
    );
    assert_eq!(
        resp.header("x-spacestorage-error"),
        Some("timeout"),
        "extension error maps to the shared cause: {}",
        resp.headers_text()
    );

    lab.stop();
}
