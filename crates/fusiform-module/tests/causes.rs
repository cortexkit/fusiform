use std::process::Command;

use cortexkit_causes::{compatible, CauseList};

fn current() -> CauseList {
    let list: CauseList = serde_json::from_slice(fusiform_module::CAUSES_JSON).unwrap();
    list.check().unwrap();
    list
}

#[test]
fn causes_print_the_release_bytes_without_a_connection() {
    let dir = tempfile::tempdir().unwrap();
    let binary = env!("CARGO_BIN_EXE_ck-fusiform");
    let report = Command::new(binary)
        .arg("--causes")
        .current_dir(dir.path())
        .env_clear()
        .output()
        .unwrap();
    assert!(report.status.success(), "{:?}", report.stderr);
    assert!(report.stderr.is_empty());
    assert_eq!(report.stdout, fusiform_module::CAUSES_JSON);
    assert_eq!(current().owner, "fusiform");
    let help = Command::new(binary).arg("--help").output().unwrap();
    assert!(help.status.success());
    assert!(String::from_utf8(help.stdout).unwrap().contains("--causes"));
    assert!(dir.path().read_dir().unwrap().next().is_none());
}

#[test]
fn released_causes_stay_compatible() {
    let Some(path) = std::env::var_os("FUSIFORM_RELEASED_CAUSES") else {
        return;
    };
    let previous: CauseList = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    previous.check().unwrap();
    let problems = compatible(&previous, &current());
    assert!(
        problems.is_empty(),
        "published causes changed: {problems:#?}"
    );
}
