#[test]
fn the_cli_does_not_depend_on_the_daemon_or_store_in_production() {
    let output = std::process::Command::new(env!("CARGO"))
        .args([
            "tree",
            "--locked",
            "-p",
            "fusiform-cli",
            "--edges",
            "normal",
            "--prefix",
            "none",
        ])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("read the CLI dependency graph");
    assert!(
        output.status.success(),
        "cargo tree failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let tree = String::from_utf8(output.stdout).expect("cargo tree emits UTF-8");
    for package in ["fusiform-module", "fusiform-store"] {
        assert!(
            !tree
                .lines()
                .any(|line| line.split_whitespace().next() == Some(package)),
            "the CLI pulls {package} into its normal dependency graph:\n{tree}"
        );
    }
}
