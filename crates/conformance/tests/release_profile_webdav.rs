//! 022 T009 — FirstBinary must still forbid the WebDAV handler (FR-013).
//!
//! WebDAV is a HandlersComplete / CompleteProduct dialect; `release-profile`
//! keeps `webdav` in the FirstBinary forbidden set and config that declares a
//! `webdav` entrypoint on a FirstBinary build MUST fail `entrypoint_unknown_handler`.

use spacestorage_config::{ValidateOptions, parse_validate};
use spacestorage_conformance::first_binary_handler_names;
use spacestorage_release_profile::{HandlerBuildSet, ReleaseProfile};
use std::path::Path;

#[test]
fn first_binary_forbids_webdav_handler() {
    let set = HandlerBuildSet::for_profile(ReleaseProfile::FirstBinary);
    assert!(
        set.is_forbidden("webdav"),
        "webdav must stay forbidden in FirstBinary"
    );
    assert!(!set.is_required("webdav"));
}

#[test]
fn handlers_complete_requires_webdav() {
    let set = HandlerBuildSet::for_profile(ReleaseProfile::HandlersComplete);
    assert!(set.is_required("webdav"));
    assert!(!set.is_forbidden("webdav"));
}

#[test]
fn first_binary_unknown_webdav_entrypoint() {
    let conf = r#"
node { name n; }
cluster { bootstrap; }
entrypoint webdav { address 127.0.0.1; port 9020; handler webdav; plaintext; }
"#;
    let err = parse_validate(
        conf,
        &Path::new("test.conf"),
        &[],
        first_binary_handler_names(),
        ValidateOptions::first_binary(),
    )
    .unwrap_err();
    assert!(
        err.iter().any(|e| e.code == "entrypoint_unknown_handler"),
        "{err:?}"
    );
}
