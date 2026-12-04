//! `--version` must answer on a bare binary, before any config gate.
//!
//! SUBC's placement ladder invoked `ck-fusiform --version` and got
//! `MissingSubcArg` with exit 1, because the argument parser required the subc
//! connection argument first. It fell back to timing an argument refusal.
//!
//! That is the failure the probe exists to prevent: a version probe runs on a
//! bare binary with no daemon context, by a deploy ladder or an incident
//! responder, which is exactly when no config is available. Gating it behind
//! config makes it fail in the only situation it is for.
//!
//! Fleet convention, from CKCRED via SUBC: name, version and build rev before
//! any config gate.

use std::io::Read;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::Mutex;
use std::time::{Duration, Instant};

fn read_pipe(pipe: impl Read + Send + 'static) -> Receiver<std::io::Result<Vec<u8>>> {
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = {
            let mut pipe = pipe;
            pipe.read_to_end(&mut bytes).map(|_| bytes)
        };
        let _ = send.send(result);
    });
    receive
}

/// Held while a test copies an executable and while any test here spawns a
/// process. On Linux a fork inherits every open descriptor until the child
/// execs, so a fork during the copy leaves the copy's write descriptor open in
/// that child for a moment. Executing the copy in that moment fails with
/// "Text file busy". Tests in this file run on parallel threads, so the copy
/// and every spawn must not overlap.
static SPAWN_LOCK: Mutex<()> = Mutex::new(());

/// `Command::output` with the spawn held under [`SPAWN_LOCK`]. Every process
/// this file starts must go through the lock, not only the bounded probes: an
/// unlocked fork during another test's copy inherits the copy's write
/// descriptor and makes executing the copy fail with "Text file busy".
fn locked_output(command: &mut Command) -> Output {
    let _guard = SPAWN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    command.output().expect("spawn ck-models")
}

fn bounded_output(command: &mut Command, budget: Duration, label: &str) -> Output {
    let deadline = Instant::now() + budget;
    let spawned = {
        let _guard = SPAWN_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
    };
    let mut child = spawned.unwrap_or_else(|error| panic!("{label} must run: {error}"));
    // Drain both pipes concurrently so a full stderr cannot block stdout (or
    // vice versa). Receiving the captured bytes has the same overall deadline.
    let stdout = read_pipe(child.stdout.take().unwrap());
    let stderr = read_pipe(child.stderr.take().unwrap());
    let status = loop {
        if let Some(status) = child
            .try_wait()
            .unwrap_or_else(|error| panic!("{label}: {error}"))
        {
            break status;
        }
        if Instant::now() >= deadline {
            child
                .kill()
                .unwrap_or_else(|error| panic!("{label}: kill after deadline: {error}"));
            child
                .wait()
                .unwrap_or_else(|error| panic!("{label}: reap after kill: {error}"));
            panic!("{label} exceeded its subprocess deadline");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let capture = |receiver: Receiver<std::io::Result<Vec<u8>>>| {
        receiver
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|error| panic!("{label}: output deadline: {error}"))
            .unwrap_or_else(|error| panic!("{label}: capture output: {error}"))
    };
    Output {
        status,
        stdout: capture(stdout),
        stderr: capture(stderr),
    }
}

/// A link to `built` named `ckdev-<suffix>`, in a scratch directory this test owns.
///
/// On this machine a `ck-` process name means a production binary placed in the
/// fleet's bin directory, so the live fleet can be told apart from test runs in
/// a process list. Running cargo's `target/*/ck-fusiform` directly would show a
/// second `ck-fusiform` beside the live module. A hard link keeps the same
/// inode and bytes, so the probe still runs exactly the binary cargo built;
/// copying is the fallback when the scratch directory is on another volume.
fn ckdev_link(built: &std::path::Path, scratch: &std::path::Path) -> std::path::PathBuf {
    let name = built
        .file_name()
        .and_then(|n| n.to_str())
        .expect("binary file name");
    let suffix = name.strip_prefix("ck-").expect("a ck- binary");
    let link = scratch.join(format!("ckdev-{suffix}"));
    let _guard = SPAWN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if std::fs::hard_link(built, &link).is_err() {
        std::fs::copy(built, &link)
            .unwrap_or_else(|error| panic!("{} -> {}: {error}", built.display(), link.display()));
    }
    link
}

#[test]
fn a_hung_version_probe_is_killed_at_its_deadline() {
    // Run this test as the sleeping child so killing it leaves no shell or
    // grandchild behind, on either Windows or Unix.
    const CHILD: &str = "FUSIFORM_SLEEP_VERSION_PROBE";
    if std::env::var_os(CHILD).is_some() {
        std::thread::sleep(Duration::from_secs(60));
        return;
    }
    let panic = std::panic::catch_unwind(|| {
        bounded_output(
            Command::new(std::env::current_exe().expect("path to the test binary"))
                .args(["--exact", "a_hung_version_probe_is_killed_at_its_deadline"])
                .env(CHILD, "1"),
            Duration::from_millis(100),
            "sleep version probe",
        );
    })
    .expect_err("the sleeping process must hit the deadline");
    assert_eq!(
        panic.downcast_ref::<String>().map(String::as_str),
        Some("sleep version probe exceeded its subprocess deadline"),
    );
}

/// `ck-models` only: cargo names its path for this package's tests
/// (`CARGO_BIN_EXE_ck-models`), so the test never guesses where the binary was
/// built. `ck-fusiform` belongs to fusiform-module, and its version probe lives
/// in that package's `manifest_probe` test for the same reason.
#[test]
fn the_cli_answers_version_with_no_arguments_and_no_daemon() {
    // Not `tempfile::tempdir()`: on a Mac that is under /var/folders, where a
    // fresh executable can be held long enough to trip the probe's deadline.
    let scratch = tempfile::Builder::new()
        .prefix("fusiform-exec-")
        .tempdir_in(fusiform_testkit::exec_scratch_base())
        .expect("scratch dir for ckdev links");
    {
        let name = "ck-models";
        let built = std::path::Path::new(env!("CARGO_BIN_EXE_ck-models"));
        let path = ckdev_link(built, scratch.path());

        for flag in ["--version", "-V"] {
            let out = bounded_output(
                Command::new(&path)
                    .arg(flag)
                    // Deliberately no SUBC_* environment and no connection
                    // argument: the bare-binary case.
                    .env_remove("SUBC_MODULE_ID")
                    .env_remove("SUBC_LAUNCH_NONCE")
                    .env_remove("XDG_RUNTIME_DIR"),
                Duration::from_secs(10),
                &format!("{name} {flag}"),
            );

            assert!(
                out.status.success(),
                "{name} {flag} exited {:?} — a version probe runs when no daemon \
                 context exists, so a config gate makes it fail exactly when it \
                 is needed. stderr: {}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr)
            );

            let line = String::from_utf8_lossy(&out.stdout);
            assert!(
                line.starts_with(name),
                "{name} {flag} must name itself first, so a forensic reading a \
                 log knows which binary answered: {line:?}"
            );
            assert!(
                line.contains("schema "),
                "{name} {flag} must state the wire schema version, which is what \
                 a consumer's compatibility question is about: {line:?}"
            );
        }
    }
}

#[test]
fn get_help_answers_without_a_daemon() {
    let output = locked_output(
        Command::new(env!("CARGO_BIN_EXE_ck-models"))
            .args(["get", "--help"])
            .env_clear(),
    );
    assert!(
        output.status.success(),
        "get --help exited {:?}: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.starts_with("Usage: ck models get "), "{help}");
    for option in ["--provider", "--model", "--rates", "--json"] {
        assert!(
            help.lines()
                .any(|line| line.trim_start().starts_with(&format!("{option} "))),
            "missing {option}: {help}"
        );
    }
    assert!(output.stderr.is_empty());
}

#[test]
fn help_wins_over_other_arguments_at_each_level() {
    let binary = env!("CARGO_BIN_EXE_ck-models");
    for flag in ["-h", "--help"] {
        let output = locked_output(Command::new(binary).args([flag]).env_clear());
        assert!(output.status.success(), "{output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains("ck models <verb> --help"), "{text}");

        for args in [
            ["workload", flag, "--model", "lab/model"],
            ["workload", "--model", flag, "--json"],
            ["workload", "--missing", "--model", flag],
        ] {
            let output = locked_output(Command::new(binary).args(args).env_clear());
            assert!(output.status.success(), "{args:?}: {output:?}");
            assert!(output.stderr.is_empty(), "{output:?}");
            let text = String::from_utf8(output.stdout).unwrap();
            assert!(text.starts_with("Usage: ck models workload "), "{text}");
            assert!(text.contains("--default"), "{text}");
        }
    }
}

#[test]
fn usage_errors_name_the_option_and_point_to_help() {
    let binary = env!("CARGO_BIN_EXE_ck-models");
    for (args, names, verb) in [
        (
            &[
                "get",
                "--model",
                "openai/gpt-6.2-astra",
                "--provider",
                "anthropic",
            ][..],
            &["--model", "--provider", "openai", "anthropic"][..],
            " get",
        ),
        (
            &["get", "--model", "openai/"][..],
            &["--model", "empty"][..],
            " get",
        ),
        (&["get", "--polls", "10"][..], &["--polls"][..], " get"),
        (
            &["get", "--provider"][..],
            &["--provider", "needs a value"][..],
            " get",
        ),
        (&["history", "--bogus"][..], &["--bogus"][..], " history"),
        (&["help", "--json"][..], &["--json"][..], ""),
    ] {
        let output = locked_output(Command::new(binary).args(args).env_clear());
        let error = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(2), "{error}");
        assert!(output.stdout.is_empty());
        for name in names {
            assert!(error.contains(name), "missing {name}: {error}");
        }
        assert!(
            error
                .trim_end()
                .ends_with(&format!("run 'ck models{verb} --help' for usage")),
            "{error}"
        );
    }
}

#[test]
fn probes_are_only_recognized_at_the_command_position() {
    let binary = env!("CARGO_BIN_EXE_ck-models");
    let domain = locked_output(Command::new(binary).arg("--ck-domain"));
    assert!(domain.status.success());
    assert!(String::from_utf8_lossy(&domain.stdout).contains("AI model catalog"));
    for probe in ["--version", "-V", "--ck-domain"] {
        let cwd = tempfile::tempdir().unwrap();
        let output = locked_output(
            Command::new(binary)
                .current_dir(cwd.path())
                .args(["status", "--subc", probe]),
        );
        assert_eq!(output.status.code(), Some(1), "{probe}: {output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("could not reach subc"));
    }
}

// Unix arguments can contain arbitrary bytes; Windows uses UTF-16 code units.
#[cfg(unix)]
#[test]
fn non_utf8_paths_reach_connection_handling_and_text_values_are_rejected() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;

    let binary = env!("CARGO_BIN_EXE_ck-models");
    let output = locked_output(Command::new(binary).args([
        OsStr::new("status"),
        OsStr::new("--subc"),
        OsStr::from_bytes(b"/dev/null/\xff"),
    ]));
    let diagnostic = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{diagnostic}");
    assert!(diagnostic.contains("could not reach subc"), "{diagnostic}");

    let output = locked_output(Command::new(binary).args([
        OsStr::new("get"),
        OsStr::new("--provider"),
        OsStr::from_bytes(b"\xff"),
    ]));
    let diagnostic = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{diagnostic}");
    assert!(
        diagnostic.contains("--provider") && diagnostic.contains("UTF-8"),
        "{diagnostic}"
    );
}

#[cfg(windows)]
#[test]
fn unpaired_surrogates_reach_connection_handling_but_are_rejected_in_text() {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt as _;

    let binary = env!("CARGO_BIN_EXE_ck-models");
    let dir = tempfile::tempdir().unwrap();
    let non_unicode = OsString::from_wide(&[0xD800]);
    let output = locked_output(
        Command::new(binary)
            .args(["status", "--subc"])
            .arg(dir.path().join(&non_unicode)),
    );
    let diagnostic = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{diagnostic}");
    assert!(diagnostic.contains("could not reach subc"), "{diagnostic}");

    let output = locked_output(
        Command::new(binary)
            .args(["get", "--provider"])
            .arg(non_unicode),
    );
    let diagnostic = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{diagnostic}");
    assert!(
        diagnostic.contains("--provider") && diagnostic.contains("UTF-8"),
        "{diagnostic}"
    );
}

#[test]
fn closed_stdout_is_a_clean_exit() {
    for flag in ["--version", "--ck-domain", "--help"] {
        let (read_end, write_end) = std::io::pipe().unwrap();
        drop(read_end);
        let output = locked_output(
            Command::new(env!("CARGO_BIN_EXE_ck-models"))
                .arg(flag)
                .stdout(write_end),
        );
        assert!(
            output.status.success(),
            "{flag}: exit {:?}; {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stderr.is_empty(), "{flag}: {output:?}");
    }
}
