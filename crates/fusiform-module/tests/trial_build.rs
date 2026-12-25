//! What the ordinary program must not have in it, and the trial build must.
//!
//! Run it with `--features trial-key-list` too: the same search then has to find every
//! value, which shows that it would find them in an ordinary program.

use std::{fs, process::Command};

const PROGRAM: &str = env!("CARGO_BIN_EXE_ck-fusiform");
const TRIAL: bool = cfg!(feature = "trial-key-list");

/// The value of a constant in the module's trial settings, which only the trial build
/// compiles.
fn setting(name: &str) -> &'static str {
    let source = include_str!("../src/trial.rs");
    let (_, value) = source
        .split_once(&format!("const {name}: &str = \""))
        .unwrap_or_else(|| panic!("no {name}"));
    value.split_once('"').unwrap().0
}

#[test]
fn only_a_trial_build_has_the_relay_address_and_the_trial_root() {
    let program = fs::read(PROGRAM).unwrap();
    let contains = |text: &str| {
        program
            .windows(text.len())
            .any(|bytes| bytes == text.as_bytes())
    };
    assert!(
        TRIAL || contains("https://models.cortexkit.io/"),
        "the ordinary program has the real store's address"
    );
    for name in ["STORE_URL", "ROOT_ID", "ROOT_PUBLIC_KEY"] {
        let value = setting(name);
        assert!(value.len() > 20, "{name}: {value:?}");
        assert_eq!(contains(value), TRIAL, "{name}: {value:?}");
    }
}

#[test]
fn only_a_trial_build_says_so_in_its_version() {
    let output = Command::new(PROGRAM).arg("--version").output().unwrap();
    let version = String::from_utf8(output.stdout).unwrap();
    assert!(version.starts_with("ck-fusiform "), "{version}");
    let says_so = version.split_whitespace().any(|word| word == "trial");
    assert_eq!(says_so, TRIAL, "{version}");
}
