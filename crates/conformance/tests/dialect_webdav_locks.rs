//! 022 T033/T034 — WebDAV US3 class 2 locking on one node and across nodes
//! (Suite A).
//!
//! Live HTTP against the real `WebDavHandler`: `LOCK` exclusive/shared with
//! `Depth`/`Timeout`/refresh, the `423 Locked` write guard with the `If:` token,
//! `UNLOCK`, lazy expiry, and the **two-handler-over-one-catalog** cross-node
//! scenario where a lock taken on handler A is honoured by handler B (US3;
//! FR-040–FR-044; SC-007).

mod support;

use support::webdav_live::{Response, WebDavLab, demo_basic_header};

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

const EXCLUSIVE: &[u8] = br#"<?xml version="1.0" encoding="utf-8"?>
<D:lockinfo xmlns:D="DAV:"><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype><D:owner><D:href>mailto:ada@example</D:href></D:owner></D:lockinfo>"#;

const SHARED: &[u8] = br#"<?xml version="1.0" encoding="utf-8"?>
<D:lockinfo xmlns:D="DAV:"><D:lockscope><D:shared/></D:lockscope><D:locktype><D:write/></D:locktype><D:owner>shared-user</D:owner></D:lockinfo>"#;

const ALLPROP: &[u8] = br#"<?xml version="1.0" encoding="utf-8"?><D:propfind xmlns:D="DAV:"><D:allprop/></D:propfind>"#;

/// Extract the `Lock-Token` header value without the surrounding `<>`.
fn lock_token(resp: &Response) -> String {
    resp.header("lock-token")
        .expect("Lock-Token header")
        .trim()
        .trim_start_matches('<')
        .trim_end_matches('>')
        .to_string()
}

#[tokio::test]
async fn exclusive_lock_carries_token_and_discovery_then_guards_writes() {
    let lab = support::webdav_live::boot_webdav("demo").await;
    assert_eq!(call(&lab, "MKCOL", "/plk", &[], b"").await.status, 201);
    let original = b"locked-content";
    assert_eq!(
        call(&lab, "PUT", "/plk/f", &[], original).await.status,
        201
    );

    // LOCK exclusive → 200 + Lock-Token + lockdiscovery/activelock body.
    let lock = call(&lab, "LOCK", "/plk/f", &[("Timeout", "Second-3600")], EXCLUSIVE).await;
    assert_eq!(lock.status, 200, "LOCK exclusive: {} {}", lock.status, lock.reason);
    let token = lock_token(&lock);
    assert!(token.starts_with("urn:uuid:"), "token shape: {token}");
    let t = lock.text();
    assert!(t.contains("<D:lockdiscovery>"), "{t}");
    assert!(t.contains("<D:activelock>"), "{t}");
    assert!(t.contains("<D:exclusive/>"), "{t}");
    assert!(t.contains(&format!("<D:href>{token}</D:href>")), "{t}");
    // The token is echoed in the discovery body inside <D:locktoken>.
    assert!(t.contains("<D:locktoken>"), "{t}");

    // supportedlock advertises exclusive + shared write.
    let pf = call(&lab, "PROPFIND", "/plk/f", &[("Depth", "0")], ALLPROP).await;
    assert_eq!(pf.status, 207);
    let pt = pf.text();
    assert!(pt.contains("<D:exclusive/>") && pt.contains("<D:shared/>"), "{pt}");
    // The active lock surfaces in lockdiscovery on PROPFIND.
    assert!(pt.contains("<D:activelock>"), "lockdiscovery must list the lock: {pt}");

    // Unguarded PUT against the exclusive lock → 423, no write.
    let blocked = call(&lab, "PUT", "/plk/f", &[], b"intruder").await;
    assert_eq!(blocked.status, 423, "unguarded PUT must be 423: {}", blocked.reason);
    assert!(blocked.text().contains("<D:lock-token-submitted/>"), "{}", blocked.text());
    let after = call(&lab, "GET", "/plk/f", &[], b"").await;
    assert_eq!(after.body, original, "guarded PUT must not have written");

    // A PUT with the correct If: token succeeds and overwrites.
    let ok = call(
        &lab,
        "PUT",
        "/plk/f",
        &[("If", &format!("(<{token}>)"))],
        b"authorized",
    )
    .await;
    assert!(ok.status == 201 || ok.status == 204, "If: PUT: {} {}", ok.status, ok.reason);
    assert_eq!(call(&lab, "GET", "/plk/f", &[], b"").await.body, b"authorized");

    // UNLOCK with a wrong token retains the lock…
    let wrong = call(&lab, "UNLOCK", "/plk/f", &[("Lock-Token", "<urn:uuid:nope>")], b"").await;
    assert_ne!(wrong.status, 204, "wrong UNLOCK token must not remove the lock");
    assert_eq!(
        call(&lab, "PUT", "/plk/f", &[], b"again").await.status,
        423,
        "lock must remain after a wrong-token UNLOCK"
    );

    // …and the correct token releases it (204), after which writes flow again.
    let unlocked = call(
        &lab,
        "UNLOCK",
        "/plk/f",
        &[("Lock-Token", &format!("<{token}>"))],
        b"",
    )
    .await;
    assert_eq!(unlocked.status, 204, "UNLOCK: {} {}", unlocked.status, unlocked.reason);
    let freed = call(&lab, "PUT", "/plk/f", &[], b"after-unlock").await;
    assert!(freed.status == 201 || freed.status == 204, "{} {}", freed.status, freed.reason);
    assert_eq!(call(&lab, "GET", "/plk/f", &[], b"").await.body, b"after-unlock");

    lab.stop();
}

#[tokio::test]
async fn shared_locks_coexist_but_exclusive_is_refused_while_shared_held() {
    let lab = support::webdav_live::boot_webdav("demo").await;
    assert_eq!(call(&lab, "MKCOL", "/pls", &[], b"").await.status, 201);
    assert_eq!(call(&lab, "PUT", "/pls/s", &[], b"shared").await.status, 201);

    let first = call(&lab, "LOCK", "/pls/s", &[("Timeout", "Second-3600")], SHARED).await;
    assert_eq!(first.status, 200, "first shared LOCK: {}", first.reason);
    let second = call(&lab, "LOCK", "/pls/s", &[("Timeout", "Second-3600")], SHARED).await;
    assert_eq!(second.status, 200, "second shared LOCK must also be granted: {}", second.reason);
    assert_ne!(lock_token(&first), lock_token(&second), "distinct tokens");

    // An exclusive lock is refused while any shared lock is held.
    let excl = call(&lab, "LOCK", "/pls/s", &[("Timeout", "Second-3600")], EXCLUSIVE).await;
    assert_eq!(excl.status, 423, "exclusive over shared: {} {}", excl.status, excl.reason);

    lab.stop();
}

#[tokio::test]
async fn timeout_refresh_via_if_and_wrong_token_fails() {
    let lab = support::webdav_live::boot_webdav("demo").await;
    assert_eq!(call(&lab, "MKCOL", "/plr", &[], b"").await.status, 201);
    assert_eq!(call(&lab, "PUT", "/plr/f", &[], b"x").await.status, 201);

    let lock = call(&lab, "LOCK", "/plr/f", &[("Timeout", "Second-3600")], EXCLUSIVE).await;
    assert_eq!(lock.status, 200);
    let token = lock_token(&lock);

    // Refresh: empty body, `If:` names the token, a longer Timeout.
    let refreshed = call(
        &lab,
        "LOCK",
        "/plr/f",
        &[("Timeout", "Second-7200"), ("If", &format!("(<{token}>)"))],
        b"",
    )
    .await;
    assert_eq!(refreshed.status, 200, "refresh: {} {}", refreshed.status, refreshed.reason);
    assert_eq!(lock_token(&refreshed), token, "refresh keeps the same token");
    assert!(
        refreshed.text().contains("<D:timeout>Second-7200</D:timeout>"),
        "refresh must apply the new timeout: {}",
        refreshed.text()
    );

    // Wrong-token refresh → 412, original lock untouched.
    let bad = call(
        &lab,
        "LOCK",
        "/plr/f",
        &[("Timeout", "Second-7200"), ("If", "(<urn:uuid:wrong>)")],
        b"",
    )
    .await;
    assert_eq!(bad.status, 412, "wrong-token refresh: {} {}", bad.status, bad.reason);
    assert_eq!(
        call(&lab, "PUT", "/plr/f", &[], b"y").await.status,
        423,
        "the original lock must still guard writes"
    );

    lab.stop();
}

#[tokio::test]
async fn expired_lock_is_purged_and_no_longer_blocks() {
    let lab = support::webdav_live::boot_webdav("demo").await;
    assert_eq!(call(&lab, "MKCOL", "/ple", &[], b"").await.status, 201);
    assert_eq!(call(&lab, "PUT", "/ple/f", &[], b"x").await.status, 201);

    // `Timeout: Second-0` expires on creation.
    let lock = call(&lab, "LOCK", "/ple/f", &[("Timeout", "Second-0")], EXCLUSIVE).await;
    assert_eq!(lock.status, 200, "zero-timeout LOCK is granted: {}", lock.reason);

    // The next access lazily purges it, so an unguarded write now succeeds.
    let write = call(&lab, "PUT", "/ple/f", &[], b"after-expiry").await;
    assert!(
        write.status == 201 || write.status == 204,
        "expired lock must not block: {} {}",
        write.status,
        write.reason
    );
    assert_eq!(call(&lab, "GET", "/ple/f", &[], b"").await.body, b"after-expiry");

    lab.stop();
}

#[tokio::test]
async fn depth_infinity_lock_applies_to_descendants() {
    let lab = support::webdav_live::boot_webdav("demo").await;
    assert_eq!(call(&lab, "MKCOL", "/pdi", &[], b"").await.status, 201);

    // Lock the collection with Depth: infinity.
    let lock = call(
        &lab,
        "LOCK",
        "/pdi/",
        &[("Depth", "infinity"), ("Timeout", "Second-3600")],
        EXCLUSIVE,
    )
    .await;
    assert_eq!(lock.status, 200, "collection LOCK: {} {}", lock.status, lock.reason);
    let t = lock.text();
    assert!(t.contains("<D:depth>infinity</D:depth>"), "{t}");

    // A write to a descendant (which would create it) is guarded.
    let blocked = call(&lab, "PUT", "/pdi/child/deep", &[], b"nope").await;
    assert_eq!(
        blocked.status, 423,
        "Depth: infinity lock must cover descendants: {} {}",
        blocked.status, blocked.reason
    );

    // A resource outside the locked subtree is unaffected.
    assert_eq!(call(&lab, "MKCOL", "/pdi2", &[], b"").await.status, 201);
    assert_eq!(call(&lab, "PUT", "/pdi2/f", &[], b"ok").await.status, 201);

    lab.stop();
}

#[tokio::test]
async fn lock_on_one_handler_is_honoured_by_another_sharing_the_catalog() {
    // US3 sc.8 / SC-007: the lock store is a hidden per-namespace container in
    // the shared catalog, so **any node** honours a lock taken elsewhere.
    let (a, b) = support::webdav_live::two_handlers_one_catalog("demo").await;
    assert_eq!(call(&a, "MKCOL", "/pxn", &[], b"").await.status, 201);
    assert_eq!(call(&a, "PUT", "/pxn/f", &[], b"cross-node").await.status, 201);

    let lock = call(&a, "LOCK", "/pxn/f", &[("Timeout", "Second-3600")], EXCLUSIVE).await;
    assert_eq!(lock.status, 200, "LOCK on A: {} {}", lock.status, lock.reason);
    let token = lock_token(&lock);

    // Handler B, sharing the catalog, sees the lock and refuses an unguarded PUT.
    let blocked = call(&b, "PUT", "/pxn/f", &[], b"intruder-b").await;
    assert_eq!(
        blocked.status, 423,
        "handler B must honour the lock taken on A: {} {}",
        blocked.status,
        blocked.reason
    );
    assert_eq!(call(&b, "GET", "/pxn/f", &[], b"").await.body, b"cross-node");

    // Handler B accepts the write when the token is submitted.
    let ok = call(&b, "PUT", "/pxn/f", &[("If", &format!("(<{token}>)"))], b"via-b").await;
    assert!(ok.status == 201 || ok.status == 204, "B with token: {} {}", ok.status, ok.reason);

    // And B can release the lock A created; A then sees it gone.
    let unlocked = call(&b, "UNLOCK", "/pxn/f", &[("Lock-Token", &format!("<{token}>"))], b"").await;
    assert_eq!(unlocked.status, 204, "cross-node UNLOCK: {} {}", unlocked.status, unlocked.reason);
    assert!(matches!(
        call(&a, "PUT", "/pxn/f", &[], b"free").await.status,
        201 | 204
    ));

    a.stop();
    b.stop();
}
