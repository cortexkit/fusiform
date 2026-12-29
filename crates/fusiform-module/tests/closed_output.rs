use std::process::{Command, Output, Stdio};

fn run(args: &[&str], stdout: Stdio) -> Output {
    run_with_stdio(args, stdout, Stdio::piped())
}

fn run_with_stdio(args: &[&str], stdout: Stdio, stderr: Stdio) -> Output {
    let home = tempfile::tempdir().unwrap();
    Command::new(env!("CARGO_BIN_EXE_ck-fusiform"))
        .args(args)
        .env_clear()
        .envs(std::env::var_os("SystemRoot").map(|root| ("SystemRoot", root)))
        .env("XDG_DATA_HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .stdout(stdout)
        .stderr(stderr)
        .output()
        .unwrap()
}

fn closed_pipe() -> Stdio {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    writer.into()
}

#[test]
fn closed_stdout_allows_human_probes() {
    for args in [&["--version"][..], &["--help"], &["doctor", "--help"]] {
        let output = run(args, closed_pipe());
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert!(output.stderr.is_empty(), "{args:?}: {output:?}");
    }
}

#[test]
fn closed_stdout_rejects_machine_output() {
    for (args, diagnostic) in [
        (&["--manifest"][..], "could not write stdout"),
        (&["--causes"][..], "could not write stdout"),
        (
            &["restore", "--here", "--json"][..],
            "Could not write the restore answer",
        ),
    ] {
        let output = run(args, closed_pipe());
        assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(stderr.lines().count(), 1, "{args:?}: {stderr}");
        assert!(stderr.contains(diagnostic), "{args:?}: {stderr}");
    }
}

#[test]
fn restore_keeps_its_failure_status_when_the_diagnostic_pipe_is_closed_too() {
    let output = run_with_stdio(
        &["restore", "--here", "--json"],
        closed_pipe(),
        closed_pipe(),
    );
    assert_eq!(output.status.code(), Some(1), "{output:?}");

    let usage = run_with_stdio(&["restore", "--here"], closed_pipe(), closed_pipe());
    assert_eq!(usage.status.code(), Some(2), "{usage:?}");
}

#[test]
fn closed_stdout_fails_the_doctor_check_without_panicking() {
    let output = run(&["doctor", "check", "--json"], closed_pipe());
    assert_eq!(output.status.code(), Some(1), "{output:?}");
}

#[cfg(target_os = "linux")]
#[test]
fn stdout_full_is_an_error_for_probes_and_documents() {
    for args in [&["--version"][..], &["--manifest"]] {
        let full = std::fs::File::options()
            .write(true)
            .open("/dev/full")
            .unwrap();
        let output = run(args, full.into());
        assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(stderr.lines().count(), 1, "{args:?}: {stderr}");
        assert!(stderr.contains("No space left"), "{args:?}: {stderr}");
    }
}
