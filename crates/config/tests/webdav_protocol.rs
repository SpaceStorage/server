//! 022 T010 — `protocols.webdav` parse tests + defaults.
//!
//! Knobs per contracts/config-directives.md: `realm` (`"SpaceStorage"`),
//! `lock_timeout_default` (3600 s), `lock_timeout_max` (604800 s),
//! `propfind_cap` (10000), `locks_container` (`".webdav_locks"`).

use spacestorage_config::{NodeConfig, ValidateOptions, parse_validate};
use std::path::Path;
use std::time::Duration;

fn parse(text: &str) -> Result<NodeConfig, Vec<spacestorage_config::ConfigError>> {
    parse_validate(
        text,
        Path::new("webdav-protocol.conf"),
        &[],
        &["admin", "admin-http", "webdav"],
        ValidateOptions::fixtures_offline(),
    )
    .map(|(cfg, _)| cfg)
}

const BASE: &str = "disable admin;\ndisable admin-http;\n";

#[test]
fn webdav_protocol_defaults() {
    let cfg = parse(BASE).expect("base config validates");
    assert_eq!(cfg.protocols.webdav.realm, "SpaceStorage");
    assert_eq!(
        cfg.protocols.webdav.lock_timeout_default,
        Duration::from_secs(3600)
    );
    assert_eq!(
        cfg.protocols.webdav.lock_timeout_max,
        Duration::from_secs(604800)
    );
    assert_eq!(cfg.protocols.webdav.propfind_cap, 10_000);
    assert_eq!(cfg.protocols.webdav.locks_container, ".webdav_locks");
}

#[test]
fn webdav_protocol_directives_parsed() {
    let text = format!(
        "{BASE}protocols {{\n  webdav {{\n    realm \"DavRealm\";\n    lock_timeout_default 120;\n    lock_timeout_max 7200;\n    propfind_cap 500;\n    locks_container \".dav_locks\";\n  }}\n}}\n"
    );
    let cfg = parse(&text).expect("webdav config validates");
    assert_eq!(cfg.protocols.webdav.realm, "DavRealm");
    assert_eq!(
        cfg.protocols.webdav.lock_timeout_default,
        Duration::from_secs(120)
    );
    assert_eq!(
        cfg.protocols.webdav.lock_timeout_max,
        Duration::from_secs(7200)
    );
    assert_eq!(cfg.protocols.webdav.propfind_cap, 500);
    assert_eq!(cfg.protocols.webdav.locks_container, ".dav_locks");
}

#[test]
fn duplicate_webdav_entrypoint_address_rejected() {
    let text = "node { name n; }\ncluster { bootstrap; }\n\
entrypoint webdav { address 127.0.0.1; port 9020; handler webdav; plaintext; }\n\
entrypoint webdav-b { address 127.0.0.1; port 9020; handler webdav; plaintext; }\n";
    let err = parse(text).unwrap_err();
    assert!(
        err.iter().any(|e| e.code == "entrypoint_duplicate_address"),
        "{err:?}"
    );
}

#[test]
fn webdav_entrypoint_fixture_parses() {
    // T004 fixtures are exercised here so they cannot drift silently.
    for name in [
        "webdav-entrypoint.conf",
        "webdav-limits-raised.conf",
        "webdav-multi-namespace.conf",
        "webdav-tls.conf",
    ] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../specs/022-webdav-protocol/contracts/fixtures")
            .join(name);
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        let cfg = parse(&text).unwrap_or_else(|err| panic!("{name} must validate: {err:?}"));
        assert_eq!(cfg.protocols.webdav.realm, "SpaceStorage", "{name}");
    }
}
