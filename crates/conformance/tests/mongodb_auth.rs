//! MongoDB authentication conformance (`026` T029–T031, T034).
//!
//! SCRAM-SHA-256 against the product principal store; the URI `authSource` is
//! the authorization database, never the data command's `$db`.

mod support;

use spacestorage_handler_mongodb::auth::{base64_decode, base64_encode};
use spacestorage_handler_mongodb::bson::{Bson, Document, doc};
use spacestorage_handler_mongodb::MongoDbAuth;
use support::mongodb_live::{
    MongoConn, MongoLab, hmac_sha256, parse_server_first, pbkdf2_sha256,
};

fn binary(bytes: &[u8]) -> Bson {
    Bson::Binary(spacestorage_handler_mongodb::bson::Binary {
        subtype: spacestorage_handler_mongodb::bson::spec::BinarySubtype::Generic,
        bytes: bytes.to_vec(),
    })
}

/// Drive `saslStart` + `saslContinue` with `password` and return the final reply.
async fn scram(conn: &mut MongoConn, login: &str, password: &str, auth_source: &str) -> Document {
    let client_first_bare = format!("n={login},r=testnonce");
    let start = conn
        .command(
            auth_source,
            doc! {
                "saslStart": 1i32,
                "mechanism": "SCRAM-SHA-256",
                "payload": binary(format!("n,,{client_first_bare}").as_bytes()),
            },
        )
        .await;
    if start.get_f64("ok").unwrap_or(0.0) != 1.0 {
        return start;
    }
    let server_first = String::from_utf8(match start.get("payload") {
        Some(Bson::Binary(b)) => b.bytes.clone(),
        _ => panic!("server-first payload missing: {start:?}"),
    })
    .unwrap();
    let (server_nonce, salt, iterations) = parse_server_first(&server_first);
    let salted = pbkdf2_sha256(password.as_bytes(), &salt, iterations);
    let client_key = hmac_sha256(&salted, b"Client Key");
    let stored_key = <sha2::Sha256 as sha2::Digest>::digest(client_key);
    let server_key = hmac_sha256(&salted, b"Server Key");
    let final_without_proof = format!("c=biws,r={server_nonce}");
    let auth_message = format!("{client_first_bare},{server_first},{final_without_proof}");
    let signature = hmac_sha256(&stored_key, auth_message.as_bytes());
    let mut proof = [0u8; 32];
    for i in 0..32 {
        proof[i] = client_key[i] ^ signature[i];
    }
    let final_msg = format!("{final_without_proof},p={}", base64_encode(&proof));
    let done = conn
        .command(
            auth_source,
            doc! {
                "saslContinue": 1i32,
                "conversationId": 1i32,
                "payload": binary(final_msg.as_bytes()),
            },
        )
        .await;
    if done.get_f64("ok").unwrap_or(0.0) == 1.0 {
        // T105: the server-final-message must carry `v=<signature>`, not the
        // bare signature, or a stock driver fails after a "successful" exchange.
        let server_final = String::from_utf8(match done.get("payload") {
            Some(Bson::Binary(b)) => b.bytes.clone(),
            _ => panic!("server-final payload missing: {done:?}"),
        })
        .unwrap();
        let sent = server_final
            .strip_prefix("v=")
            .unwrap_or_else(|| panic!("server-final is not `v=...`: {server_final}"));
        let expected = hmac_sha256(&server_key, auth_message.as_bytes());
        assert_eq!(
            sent,
            base64_encode(&expected),
            "server signature does not match ServerKey: {server_final}"
        );
    }
    done
}

/// MDB-AUTH-001 / FR-MDB-020/022: authentication resolves against `authSource`,
/// so a command on a different (but bound) `$db` succeeds.
#[tokio::test]
async fn scram_sha256_ok() {
    let lab = MongoLab::start_with_auth(MongoDbAuth::bootstrap(
        "demo",
        "demo",
        &["app", "admin"],
    ))
    .await;
    let mut conn = lab.connect().await;

    let done = scram(&mut conn, "demo", "demo", "admin").await;
    assert_eq!(done.get_f64("ok").unwrap(), 1.0, "{done:?}");
    assert!(done.get_bool("done").unwrap_or(false));

    // RFC 5802 server-final-message form (T105): `v=<base64 signature>`.
    let server_final = match done.get("payload") {
        Some(Bson::Binary(bytes)) => String::from_utf8(bytes.bytes.clone()).unwrap(),
        other => panic!("server-final payload missing: {other:?}"),
    };
    assert!(server_final.starts_with("v="), "{server_final}");
    assert_eq!(
        base64_decode(&server_final[2..]).unwrap().len(),
        32,
        "server signature must be a 32-byte HMAC: {server_final}"
    );
    assert!(
        !server_final.contains(','),
        "server-final is a single `v=` field: {server_final}"
    );

    // `delete` on a missing collection is a no-op success (FR-MDB-035): the
    // command is admitted on the data `$db` even though authentication used a
    // different `authSource`.
    let reply = conn
        .command(
            "app",
            doc! { "delete": "docs", "deletes": Bson::Array(vec![]) },
        )
        .await;
    assert_eq!(reply.get_f64("ok").unwrap(), 1.0, "{reply:?}");
    assert_eq!(reply.get_i32("n").unwrap(), 0, "{reply:?}");
    assert!(!reply.contains_key("code"), "{reply:?}");
}

/// MDB-AUTH-002 / FR-MDB-023: an unbound principal — including `admin` — fails
/// authentication, while the handshake and SASL commands still run.
#[tokio::test]
async fn unbound_principal() {
    let lab = MongoLab::start_with_auth(MongoDbAuth::bootstrap("nobody", "pw", &[])).await;
    let mut conn = lab.connect().await;
    let reply = scram(&mut conn, "nobody", "pw", "admin").await;
    assert_eq!(reply.get_i32("code").unwrap(), 18, "{reply:?}");
    // No collection was created as a side effect of the failed conversation.
    assert_eq!(lab.catalog.read().unwrap().list().count(), 0);
}

/// MDB-AUTH-002 / FR-MDB-023, product `admin`: `admit_tenant_login` alone would
/// accept an unbound `admin`; this protocol must not.
#[tokio::test]
async fn unbound_admin_refused() {
    let lab = MongoLab::start_with_auth(MongoDbAuth::bootstrap("admin", "pw", &[])).await;
    let mut conn = lab.connect().await;

    // Handshake and SASL still run.
    for (name, value) in [
        ("hello", Bson::Int32(1)),
        ("isMaster", Bson::Int32(1)),
        ("buildInfo", Bson::Int32(1)),
        ("ping", Bson::Int32(1)),
    ] {
        let reply = conn.command("admin", doc! { (name): value }).await;
        assert_eq!(reply.get_f64("ok").unwrap(), 1.0, "{name}: {reply:?}");
    }
    let start = conn
        .command(
            "admin",
            doc! {
                "saslStart": 1i32,
                "mechanism": "SCRAM-SHA-256",
                "payload": binary(b"n,,n=admin,r=x"),
            },
        )
        .await;
    assert_eq!(start.get_i32("code").unwrap(), 18, "{start:?}");

    // Non-exempt commands: refused, never admitted.
    for (db, body) in [
        ("app", doc! { "find": "docs" }),
        ("app", doc! { "insert": "docs" }),
        ("admin", doc! { "listDatabases": 1i32 }),
        ("admin", doc! { "renameCollection": "a.b", "to": "a.c" }),
        ("admin", doc! { "createUser": "x" }),
        ("admin", doc! { "usersInfo": 1i32 }),
    ] {
        let reply = conn.command(db, body).await;
        let code = reply.get_i32("code").unwrap_or(0);
        assert!(
            matches!(code, 13 | 115),
            "expected unauthorized / not_supported, got {reply:?}"
        );
    }
    assert_eq!(lab.catalog.read().unwrap().list().count(), 0);
}

/// MDB-AUTH-003 / FR-MDB-021: refused mechanisms echo the exact client string;
/// `saslSupportedMechs` lists only SCRAM-SHA-256.
#[tokio::test]
async fn mechanism_refused() {
    let lab = MongoLab::start().await;
    let mut conn = lab.connect().await;
    for mechanism in ["SCRAM-SHA-1", "MONGODB-X509", "PLAIN"] {
        let reply = conn
            .command(
                "admin",
                doc! {
                    "saslStart": 1i32,
                    "mechanism": mechanism,
                    "payload": binary(b""),
                },
            )
            .await;
        assert_eq!(reply.get_i32("code").unwrap(), 334, "{reply:?}");
        assert_eq!(
            reply.get_str("errmsg").unwrap(),
            format!("not_supported:{mechanism}")
        );
        assert!(
            !reply.get_str("errmsg").unwrap().contains("LDAP"),
            "the client string is echoed, never synthesized"
        );
    }

    let hello = conn
        .command(
            "admin",
            doc! { "hello": 1i32, "saslSupportedMechs": "admin.demo" },
        )
        .await;
    assert_eq!(
        hello.get_array("saslSupportedMechs").unwrap(),
        &vec![Bson::String("SCRAM-SHA-256".into())]
    );
}

/// MDB-AUTH-004 / FR-MDB-022: a bad proof is `AuthenticationFailed` (18); a
/// command database outside the binding is `unauthorized:M` (13); an
/// `authSource` the principal may not use fails authentication even when the
/// data `$db` is allowed.
#[tokio::test]
async fn wrong_password_and_wrong_namespace() {
    let lab = MongoLab::start_with_auth(MongoDbAuth::bootstrap(
        "demo",
        "demo",
        &["app", "admin"],
    ))
    .await;
    let mut conn = lab.connect().await;

    // Wrong password.
    let bad = scram(&mut conn, "demo", "wrong", "admin").await;
    assert_eq!(bad.get_i32("code").unwrap(), 18, "{bad:?}");

    // A fresh connection: authentication source the principal may not use.
    let mut conn = lab.connect().await;
    let wrong_source = scram(&mut conn, "demo", "demo", "other").await;
    assert_eq!(wrong_source.get_i32("code").unwrap(), 18, "{wrong_source:?}");

    // Authenticated, but the data command names an unbound database.
    let mut conn = lab.connect().await;
    let done = scram(&mut conn, "demo", "demo", "admin").await;
    assert_eq!(done.get_f64("ok").unwrap(), 1.0, "{done:?}");
    let reply = conn.command("other", doc! { "find": "docs" }).await;
    assert_eq!(reply.get_i32("code").unwrap(), 13, "{reply:?}");
    assert_eq!(reply.get_str("errmsg").unwrap(), "unauthorized:other");
    assert!(
        lab.catalog
            .read()
            .unwrap()
            .describe("other", "docs")
            .is_err(),
        "no data access on an unauthorized namespace"
    );
}
