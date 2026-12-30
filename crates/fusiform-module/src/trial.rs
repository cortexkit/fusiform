//! What the `trial-key-list` build reads and trusts instead of the real model store.
//!
//! The private half of the root is public: it stands in `src/bin/trial-relay.rs`, so
//! anybody can sign a list for this build. It is for test computers only. No release
//! may have this feature: the release scripts refuse a program whose `--version` says
//! `trial`, and `tests/trial_build.rs` looks for these three values in the ordinary
//! program.

use fusiform_release::decode_release_public_key;

use crate::source::Source;

/// Where `trial-relay` listens.
pub const STORE_URL: &str = "http://127.0.0.1:8799/";
/// Where a trial CortexKit service fetches its own copy of the key list.
pub const DAEMON_KEY_LIST_PATH: &str = "/daemon/cortexkit-keys.json";
/// Saved states tell roots apart by this name, so no other root may ever have it.
pub const ROOT_ID: &str = "public-trial-root-2026-12";
pub const ROOT_PUBLIC_KEY: &str = "S3y5YKWAmv7S3MUkHx0tZdnF0_zo5d6vjbdk4RA0LaM";

/// What health says beside everything else.
pub const NOTICE: &str =
    "this is a trial build: it trusts a public test key and reads a relay on this computer";

/// The relay on this computer, with lists signed by the trial root.
pub fn source() -> Source {
    let public_key =
        decode_release_public_key(ROOT_PUBLIC_KEY).expect("the trial root is a valid key");
    let root = cortexkit_trust::TrustRoot {
        key_id: ROOT_ID.into(),
        public_key,
    };
    Source::with_trust_root(STORE_URL.into(), root, None)
}
