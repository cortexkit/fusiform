//! `ck-fusiform --manifest` prints the registration manifest on a bare binary,
//! and version, help, and option refusals are also available without a daemon.
//!
//! Before installing a new build, the fleet's deployment tooling runs
//! `--manifest` on the staged binary, with no daemon running, and compares the
//! manifest's `provenance` (the commit the build was made from) with the commit
//! the deployment request names. A binary that doesn't answer `--manifest`
//! leaves that check unable to run.
//!
//! The probe runs the binary cargo built for this package
//! (`CARGO_BIN_EXE_ck-fusiform`), through a `ckdev-` link: on this machine a
//! `ck-` process name means a placed production binary.

use std::io::{self, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use subc_protocol::manifest::ModuleManifest;
use subc_protocol::PROTOCOL_VERSION;

/// Links the built `ck-fusiform` to a `ckdev-` name in `scratch`.
///
/// One link serves every probe in this file, made by the one test that runs
/// them in sequence. When the hard link falls back to a copy, the copy is a
/// file open for writing; on Linux, a process another test thread forks in that
/// moment inherits the open file, and executing it then fails with "Text file
/// busy". Two tests each copying and executing their own link hit exactly that.
fn ckdev_link(scratch: &std::path::Path) -> std::path::PathBuf {
    let built = std::path::Path::new(env!("CARGO_BIN_EXE_ck-fusiform"));
    let link = scratch.join(format!("ckdev-fusiform{}", std::env::consts::EXE_SUFFIX));
    if std::fs::hard_link(built, &link).is_err() {
        std::fs::copy(built, &link).expect("copy ck-fusiform to the ckdev name");
    }
    link
}

/// Runs `link` with `args`, as deployment tooling would on a bare binary,
/// and returns its output.
fn probe(link: &std::path::Path, args: &[&str]) -> std::process::Output {
    let label = format!("{} {args:?}", link.display());
    let deadline = Instant::now() + Duration::from_secs(10);
    let child = Command::new(link)
        .args(args)
        // The bare-binary case: no connection argument and no supervisor
        // environment, which is how the gate runs it.
        .env_remove("SUBC_MODULE_ID")
        .env_remove("SUBC_LAUNCH_NONCE")
        .env_remove("SUBC_LAUNCH_NONCE_FD")
        .env_remove("XDG_RUNTIME_DIR")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|error| panic!("{label} must start: {error}"));
    fusiform_testkit::collect_probe_output(child, deadline, &label)
}

#[test]
fn the_daemon_binary_answers_manifest_and_version_with_no_daemon() {
    // Not `tempfile::tempdir()`: on a Mac that is under /var/folders, where a
    // fresh executable can be held long enough to trip the probe's deadline.
    let scratch = tempfile::Builder::new()
        .prefix("fusiform-exec-")
        .tempdir_in(fusiform_testkit::exec_scratch_base())
        .expect("scratch dir for the ckdev link");
    let link = ckdev_link(scratch.path());
    manifest_is_printed(&link);
    version_is_answered(&link);
    help_and_unknown_option_are_answered(&link);
    probe_drains_large_output_from_both_pipes();
}

const LARGE_OUTPUT: usize = 2 * 1024 * 1024;

fn probe_drains_large_output_from_both_pipes() {
    let child = std::env::current_exe().expect("path to the test binary");
    let output = probe(
        &child,
        &[
            "--ignored",
            "--exact",
            "manifest_probe::large_output_probe_child",
            "--nocapture",
        ],
    );
    assert!(output.status.success());
    assert!(output
        .stdout
        .split(|&byte| byte == b'\n')
        .any(|line| { line.len() == LARGE_OUTPUT && line.iter().all(|&byte| byte == b'o') }));
    assert_eq!(output.stderr.len(), LARGE_OUTPUT);
    assert!(output.stderr.iter().all(|&byte| byte == b'e'));
}

#[test]
#[ignore = "subprocess fixture for the manifest probe"]
fn large_output_probe_child() {
    // Both streams exceed a pipe buffer; waiting for exit before reading would
    // leave the child unable to finish writing.
    let mut stdout = io::stdout().lock();
    stdout.write_all(b"\n").unwrap();
    stdout.write_all(&vec![b'o'; LARGE_OUTPUT]).unwrap();
    stdout.write_all(b"\n").unwrap();
    io::stderr().write_all(&vec![b'e'; LARGE_OUTPUT]).unwrap();
}

fn manifest_is_printed(link: &std::path::Path) {
    let output = probe(link, &["--manifest"]);
    assert!(
        output.status.success(),
        "--manifest exited {:?}: the gate runs it with no daemon, so it must not \
         need one. stderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );

    let printed: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("--manifest prints one JSON value");

    // The whole printed value equals the library's, so the binary prints the
    // manifest the module registers with, provenance included, rather than a
    // separate copy that could drift from it.
    assert_eq!(printed, fusiform_module::manifest_json());
    assert_eq!(printed["display_name"].as_str(), Some("Model Catalog"));
    assert_eq!(printed["module_name"].as_str(), Some("Fusiform"));
    assert_eq!(printed["icon"].as_str(), Some("library"));
    assert_eq!(printed["runtime_computed"], serde_json::json!([]));

    // Decoded through the protocol's own type, which is what the gate does and
    // which refuses a malformed `runtime_computed`.
    let manifest: ModuleManifest =
        serde_json::from_value(printed).expect("the printed manifest decodes as a ModuleManifest");
    assert_eq!(manifest.module_id, fusiform_module::MODULE_ID);
    assert_eq!(manifest.module_name.as_deref(), Some("Fusiform"));
    assert_eq!(manifest.protocol_ver, PROTOCOL_VERSION);
    let poller = manifest
        .self_signals
        .as_ref()
        .and_then(|signals| signals.iter().find(|signal| signal.name == "catalog_poll"))
        .expect("the signed catalog poller is advertised");
    assert!(matches!(
        poller.cadence,
        Some(subc_protocol::manifest::SignalCadence::Literal {
            interval_ms: 600_000
        })
    ));
}

/// `--version` and `-V` answer on the bare binary with no daemon context, the
/// way deployment tooling or an incident responder runs them. The CLI crate's
/// version test covers `ck-models`; this binary belongs to this package, so
/// its probe lives here, where cargo names its path (`CARGO_BIN_EXE_*`)
/// instead of a test guessing it from its own location.
fn version_is_answered(link: &std::path::Path) {
    for flag in ["--version", "-V"] {
        let output = probe(link, &[flag]);
        assert!(
            output.status.success(),
            "ck-fusiform {flag} exited {:?}: a version probe runs where no daemon \
             context exists. stderr: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
        let line = String::from_utf8_lossy(&output.stdout);
        assert!(
            line.starts_with("ck-fusiform"),
            "ck-fusiform {flag} must name itself first: {line:?}"
        );
        assert!(
            line.contains("schema "),
            "ck-fusiform {flag} must state the wire schema version: {line:?}"
        );
    }
}

fn help_and_unknown_option_are_answered(link: &std::path::Path) {
    let help = probe(link, &["--help"]);
    let short = probe(link, &["-h"]);
    let unknown = probe(link, &["--bogus"]);
    assert_eq!(
        [
            help.status.code(),
            short.status.code(),
            unknown.status.code()
        ],
        [Some(0), Some(0), Some(2)],
        "stderr for --help, -h, --bogus: {:?}",
        [&help, &short, &unknown].map(|out| String::from_utf8_lossy(&out.stderr)),
    );

    assert_eq!(help.stdout, short.stdout);
    assert!(help.stderr.is_empty() && short.stderr.is_empty());
    let text = String::from_utf8(help.stdout).unwrap();
    for expected in [
        "Usage: ck-fusiform",
        "Model Catalog",
        "CortexKit daemon",
        "ck models --help",
    ] {
        assert!(
            text.contains(expected),
            "missing {expected:?} in help: {text}"
        );
    }
    for option in ["--version", "--manifest", "--subc <connection-file>"] {
        assert!(
            text.lines()
                .any(|line| line.trim_start().starts_with(option)),
            "missing option {option}: {text}"
        );
    }
    for rejected in [
        unknown,
        probe(link, &["--subc", "--connection-file", "--bogus"]),
        probe(link, &["--subc=connection-file", "--bogus"]),
    ] {
        assert_eq!(rejected.status.code(), Some(2), "{rejected:?}");
        assert!(rejected.stdout.is_empty());
        assert_eq!(
            String::from_utf8(rejected.stderr).unwrap().trim_end(),
            "ck-fusiform: unknown option \"--bogus\"; run 'ck-fusiform --help'",
        );
    }
}
