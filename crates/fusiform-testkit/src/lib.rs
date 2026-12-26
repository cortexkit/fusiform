#![forbid(unsafe_code)]

//! Test helpers shared across fusiform's crates.
//!
//! Dev-only. Nothing here ships in a binary; every dependent lists it under
//! `[dev-dependencies]`.

use std::ffi::OsStr;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Output};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

/// Collect an already spawned probe with piped stdout and stderr. The deadline
/// covers both child exit and output capture, and a timed-out child is reaped.
pub fn collect_probe_output(mut child: Child, deadline: Instant, label: &str) -> Output {
    // Drain both pipes concurrently so a full pipe cannot keep the child from
    // exiting. The receive also needs a deadline if another process holds a pipe.
    let stdout = read_pipe(child.stdout.take().expect("pipe probe stdout"));
    let stderr = read_pipe(child.stderr.take().expect("pipe probe stderr"));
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
    let capture = |receiver: Receiver<io::Result<Vec<u8>>>| {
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

fn read_pipe(mut pipe: impl Read + Send + 'static) -> Receiver<io::Result<Vec<u8>>> {
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = pipe.read_to_end(&mut bytes).map(|_| bytes);
        let _ = send.send(result);
    });
    receive
}

#[cfg(windows)]
pub mod windows_acl {
    use std::path::Path;
    use std::process::Command;

    /// Run a test ACL operation using Windows PowerShell's .NET ACL APIs.
    pub fn run(path: &Path, script: &str) -> String {
        let output = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command"])
            .arg(format!("$ErrorActionPreference = 'Stop'; {script}"))
            .env("FUSIFORM_TEST_ACL_PATH", path)
            .output()
            .expect("run Windows PowerShell");
        assert!(
            output.status.success(),
            "ACL operation on {} failed: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    /// Toggle a denial of new files in an owned scratch directory. The rule
    /// does not change children's ACLs or prevent the directory's removal.
    pub fn set_file_creation_denied(path: &Path, denied: bool) {
        let edit = if denied {
            "$acl.AddAccessRule($rule)"
        } else {
            "$acl.RemoveAccessRuleSpecific($rule)"
        };
        run(
            path,
            &format!(
                r#"
$path = $env:FUSIFORM_TEST_ACL_PATH
$sid = [Security.Principal.WindowsIdentity]::GetCurrent().User
$acl = [IO.Directory]::GetAccessControl($path)
$rule = [Security.AccessControl.FileSystemAccessRule]::new($sid, 'CreateFiles', 'Deny')
{edit}
[IO.Directory]::SetAccessControl($path, $acl)
"#
            ),
        );
    }
}

/// The base directory for scratch copies or links of built binaries that a test
/// executes.
///
/// It is `$TMPDIR` when that is set, absolute, and not under macOS's
/// per-user `/var/folders` area. The fallback is the system temp directory on
/// Windows and `/tmp` on Unix. Two constraints decide the Unix choice:
/// - Inside a sandboxed worker, writes are allowed only in the checkout, the
///   task's own `$TMPDIR` and build caches, so a fixed `/tmp` path fails there.
/// - On a Mac outside the sandbox, `$TMPDIR` is under `/var/folders`, where
///   macOS can hold a freshly written executable for 30 seconds or more before
///   it runs, long enough to trip a test's deadline.
///
/// Create the actual directory inside it with
/// `tempfile::Builder::new().tempdir_in(exec_scratch_base())`.
pub fn exec_scratch_base() -> PathBuf {
    exec_scratch_base_from(std::env::var_os("TMPDIR").as_deref())
}

/// [`exec_scratch_base`] for a given `$TMPDIR` value, so the rule can be tested
/// without changing the process environment.
pub fn exec_scratch_base_from(tmpdir: Option<&OsStr>) -> PathBuf {
    let fallback = || {
        if cfg!(windows) {
            std::env::temp_dir()
        } else {
            PathBuf::from("/tmp")
        }
    };
    let Some(raw) = tmpdir.map(Path::new) else {
        return fallback();
    };
    if !raw.is_absolute() {
        return fallback();
    }
    // Canonicalized so a symlink into `/var/folders` (and `/var` itself, which
    // is a symlink to `/private/var` on macOS) is still caught. A path that
    // does not exist cannot be canonicalized and is checked as written.
    let resolved = std::fs::canonicalize(raw).unwrap_or_else(|_| raw.to_path_buf());
    let under_var_folders = [raw, resolved.as_path()]
        .iter()
        .any(|p| p.starts_with("/var/folders") || p.starts_with("/private/var/folders"));
    if under_var_folders {
        fallback()
    } else {
        raw.to_path_buf()
    }
}

/// Replace text in a fixture, and refuse to continue if nothing changed.
///
/// # Why this exists rather than a bare `str::replace`
///
/// A test that mutates a fixture and asserts the mutation is REJECTED proves
/// nothing when the mutation silently did not apply: `str::replace` returns the
/// original string when the pattern is absent, so the test runs against clean
/// input, gets the clean result, and passes. Green, with the guard it exists to
/// prove never exercised.
///
/// That is not hypothetical here. A test in `models_dev_normalization.rs`
/// shipped vacuous on exactly this: its pattern carried a trailing comma the
/// fixture did not have, so the replace was a no-op and the test asserted
/// against an unmutated document. And the same class recurred hours later in a
/// mutation probe, where an injected line was not the shape it claimed to be.
///
/// The general form, which ASTRO named: **a mutation that did not apply is
/// indistinguishable from a defect, and both present as green.** The control is
/// to verify the SETUP reached the state it claims before reading the OUTCOME.
///
/// # Panics
///
/// When `from` does not occur in `text`, naming both so the fix does not need a
/// debugger. A panic rather than a returned error because there is no correct
/// way for a caller to continue: the test that follows would be measuring the
/// wrong thing.
pub fn mutate(text: &str, from: &str, to: &str) -> String {
    let out = text.replace(from, to);
    if out == text {
        // `assert_ne!` would print both sides, and a fixture here is a
        // multi-megabyte captured document -- the failure that matters gets
        // buried under the input. The pattern and a nearby anchor are what a
        // reader needs.
        panic!(
            "the mutation did not apply: {from:?} does not occur in the fixture, \
             so this test would run against unmutated input and pass without \
             exercising anything.{}\n\
             Whitespace is the usual cause: a captured JSON document is \
             pretty-printed, so `[\"a\",\"b\"]` never appears in it.",
            nearest_hint(text, from)
        );
    }
    out
}

/// A hint at what the fixture actually contains near the failed pattern.
///
/// Takes the pattern's first few characters and shows one place they occur, so
/// the reader sees the real formatting instead of guessing at it.
fn nearest_hint(text: &str, from: &str) -> String {
    let probe: String = from.chars().take(8).collect();
    let Some(at) = text.find(probe.trim_end_matches(['"', '[', '{'])) else {
        return String::new();
    };
    let start = text[..at].rfind('\n').map_or(0, |i| i + 1);
    let end = text[at..]
        .char_indices()
        .nth(120)
        .map_or(text.len(), |(i, _)| at + i);
    format!(
        "\n\nThe fixture near that text reads:\n{}",
        &text[start..end]
    )
}

#[cfg(test)]
mod tests {
    use super::exec_scratch_base_from;
    use std::ffi::OsStr;
    use std::path::PathBuf;

    #[test]
    fn executables_use_an_absolute_tmpdir_or_platform_fallback() {
        let base = |v: Option<&str>| exec_scratch_base_from(v.map(OsStr::new));
        let fallback = if cfg!(windows) {
            std::env::temp_dir()
        } else {
            PathBuf::from("/tmp")
        };
        // The override must be used as given, rather than always falling back.
        let custom = fallback.join("fusiform-custom-tmp");
        assert_eq!(exec_scratch_base_from(Some(custom.as_os_str())), custom);
        assert_eq!(base(None), fallback);
        assert_eq!(base(Some("relative/tmp")), fallback);
    }

    // The macOS executable quarantine workaround has no Windows counterpart.
    #[cfg(unix)]
    #[test]
    fn executables_never_go_under_var_folders() {
        let base = |v: &str| exec_scratch_base_from(Some(OsStr::new(v)));
        // The macOS default TMPDIR, in both spellings, falls back to /tmp.
        assert_eq!(base("/var/folders/ab/cd/T"), PathBuf::from("/tmp"));
        assert_eq!(base("/private/var/folders/ab/cd/T"), PathBuf::from("/tmp"));
    }
}
