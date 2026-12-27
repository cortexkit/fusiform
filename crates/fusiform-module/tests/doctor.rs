use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use cortexkit_doctor::{runner, CheckOutput, EvidenceValue, Finding, FixClass, Mode, Severity};
use cortexkit_doctor_conformance::{Adapter, Outcome};
use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
use fusiform_store::{schema::MIGRATIONS, CatalogStore};
use rusqlite::Connection;

const PROGRAM: &str = env!("CARGO_BIN_EXE_ck-fusiform");
const ARCHIVE: &str = "store.models-dev-20231114T221320Z.db";

struct Homes {
    _scratch: tempfile::TempDir,
    data: PathBuf,
    config: PathBuf,
}

impl Homes {
    fn new() -> Self {
        let scratch = tempfile::tempdir().unwrap();
        let data = scratch.path().join("data # %");
        let config = scratch.path().join("config");
        for dir in [&data, &config] {
            fs::create_dir(dir).unwrap();
        }
        Self {
            _scratch: scratch,
            data,
            config,
        }
    }

    fn check(&self, mode: Mode) -> CheckOutput {
        let options = runner::Options::new()
            .with_data_home(&self.data)
            .with_config_home(&self.config);
        let output = runner::check(PROGRAM, mode, &options).unwrap();
        for finding in output.findings() {
            assert_eq!(finding.fix().class(), FixClass::None);
            assert!(finding.fix().plan().is_none());
        }
        output
    }
}

fn store_dir(data: &Path) -> PathBuf {
    data.join("cortexkit/fusiform")
}

fn create_store(data: &Path) -> CatalogStore {
    fs::create_dir_all(store_dir(data)).unwrap();
    CatalogStore::open_for_store(&StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: "default".into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: store_dir(data).join("store.db").to_str().unwrap().into(),
        },
    })
    .unwrap()
}

fn restore_here(data: &Path, args: &[&str]) -> std::process::Output {
    Command::new(PROGRAM)
        .args(args)
        .env_clear()
        .env("XDG_DATA_HOME", data)
        .output()
        .unwrap()
}

fn assert_restore_here(data: &Path, with_run: bool, unreadable: bool) {
    let mut args = vec!["restore", "--here"];
    if with_run {
        args.extend(["--run", "preview-123"]);
    }
    args.push("--json");
    let output = restore_here(data, &args);
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let line = std::str::from_utf8(&output.stdout).unwrap();
    assert_eq!(line.lines().count(), 1);
    assert!(line.ends_with('\n'));
    let json: serde_json::Value = serde_json::from_str(line).unwrap();
    let mut expected = serde_json::json!({"result":"nothing","code":"nothing",
        "sentence":"Nothing here is deleted.","needs_bytes":0});
    if unreadable {
        expected["here_now"] = serde_json::json!([{"what":"unreadable"}]);
    }
    assert_eq!(json, expected);
}

#[test]
fn restore_here_reads_a_stopped_store_and_makes_no_files() {
    let homes = Homes::new();
    assert_restore_here(&homes.data, true, false);
    assert_eq!(fs::read_dir(&homes.data).unwrap().count(), 0);
    drop(create_store(&homes.data));
    let dir = store_dir(&homes.data);
    let snapshot = || -> std::collections::BTreeMap<_, _> {
        fs::read_dir(&dir)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (entry.file_name(), fs::read(entry.path()).unwrap())
            })
            .collect()
    };
    let before = snapshot();
    assert_restore_here(&homes.data, false, false);
    assert_eq!(snapshot(), before);
    fs::write(dir.join("store.db"), b"not SQLite").unwrap();
    let damaged = snapshot();
    assert_restore_here(&homes.data, false, true);
    assert_eq!(snapshot(), damaged);

    for args in [
        vec!["restore"],
        vec!["restore", "--here"],
        vec!["restore", "--here", "--run", "--json"],
        vec!["restore", "--help"],
        vec!["restore", "--there", "--json"],
        vec!["restore", "--here", "--json", "extra"],
    ] {
        let output = restore_here(&homes.data, &args);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty());
        let error = std::str::from_utf8(&output.stderr).unwrap();
        assert_eq!(error.lines().count(), 1);
        assert!(error.ends_with(".\n"));
    }
    let help = restore_here(&homes.data, &["--help"]);
    assert!(help.status.success());
    assert_eq!(
        std::str::from_utf8(&help.stdout)
            .unwrap()
            .lines()
            .filter(|line| line.contains("restore --here"))
            .count(),
        1
    );
}

#[tokio::test]
async fn restore_here_works_while_the_module_is_running() {
    use std::{
        process::{Child, Stdio},
        time::Duration,
    };
    use subc_protocol::{Flags, Frame, FrameType, ModuleHelloAckBody, Priority, PROTOCOL_VERSION};
    use subc_transport::{
        authenticate_server, read_frame, write_atomic, write_frame, ConnectionInfo, Endpoint,
        SCHEMA_VERSION,
    };
    use tokio::{
        net::TcpListener,
        time::{sleep, timeout},
    };

    struct Running(Child);
    impl Drop for Running {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let homes = Homes::new();
    let dir = store_dir(&homes.data);
    drop(create_store(&homes.data));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let info = ConnectionInfo {
        schema: SCHEMA_VERSION,
        wire_version: None,
        endpoints: vec![Endpoint {
            host: "127.0.0.1".into(),
            port: listener.local_addr().unwrap().port(),
        }],
        key: vec![17; 32],
        daemon_id: [29; 16],
        pid: std::process::id(),
        daemon_ver: "1".into(),
    };
    let file = homes._scratch.path().join("connection.json");
    write_atomic(&file, &info).unwrap();
    let _running = Running(
        Command::new(PROGRAM)
            .arg("--subc")
            .arg(file)
            .env_clear()
            // Windows can't open a socket without it.
            .envs(std::env::var_os("SystemRoot").map(|root| ("SystemRoot", root)))
            .env("XDG_DATA_HOME", &homes.data)
            .env("XDG_CONFIG_HOME", &homes.config)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let budget = Duration::from_secs(10);
    let (mut wire, _) = timeout(budget, listener.accept()).await.unwrap().unwrap();
    authenticate_server(
        &mut wire,
        &info.key,
        &info.daemon_id,
        &info.daemon_ver,
        budget,
    )
    .await
    .unwrap();
    let hello = timeout(budget, read_frame(&mut wire))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(hello.header.ty, FrameType::Hello);
    let ack = ModuleHelloAckBody {
        negotiated_ver: PROTOCOL_VERSION,
        subc_ops: Vec::new(),
        subc_capabilities: Vec::new(),
        storage: Some(
            serde_json::to_value(StorageDescriptor {
                module_id: "fusiform".into(),
                storage_namespace: "default".into(),
                isolation: Isolation::Module,
                backend: StorageBackend::Sqlite {
                    path: dir.join("store.db").to_str().unwrap().into(),
                },
            })
            .unwrap(),
        ),
        machine_id: None,
        resume_token: None,
    };
    let frame = Frame::build(
        FrameType::HelloAck,
        Flags::new(false, Priority::Passive, false),
        0,
        0,
        hello.header.corr,
        serde_json::to_vec(&ack).unwrap(),
    )
    .unwrap();
    write_frame(&mut wire, &frame).await.unwrap();
    timeout(budget, async {
        while !dir.join("engram-catalog.json").exists() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("module opened and enrolled its store");
    assert!(dir.join("store.db-wal").exists());
    assert_restore_here(&homes.data, true, false);
}

fn write_descriptor(dir: &Path) {
    use fusiform_module::enrollment::{CATALOG_BYTES, CATALOG_FILE_NAME};
    fs::write(dir.join(CATALOG_FILE_NAME), CATALOG_BYTES).unwrap();
}

fn settings_path(config: &Path) -> PathBuf {
    let dir = config.join("cortexkit");
    fs::create_dir_all(&dir).unwrap();
    dir.join("fusiform.jsonc")
}

fn finding<'a>(output: &'a CheckOutput, code: &str, severity: Severity) -> &'a Finding {
    let result = output
        .findings()
        .iter()
        .find(|f| f.id().as_str() == code)
        .unwrap_or_else(|| panic!("missing {code} in {:?}", output.findings()));
    assert_eq!(result.severity(), severity);
    result
}

fn absent(output: &CheckOutput, code: &str) {
    assert!(!output.findings().iter().any(|f| f.id().as_str() == code));
}

#[test]
fn store_missing() {
    let homes = Homes::new();
    let output = homes.check(Mode::Quick);
    assert_eq!(output.findings().len(), 1);
    finding(&output, "store.missing", Severity::Info);

    let raw = Command::new(PROGRAM)
        .args(["doctor", "check", "--json"])
        .env_clear()
        .env("XDG_DATA_HOME", &homes.data)
        .env("XDG_CONFIG_HOME", &homes.config)
        .output()
        .unwrap();
    assert!(raw.status.success());
    assert_eq!(
        CheckOutput::decode(&raw.stdout).unwrap().findings(),
        output.findings()
    );
    println!("{}", String::from_utf8_lossy(&raw.stdout));
}

#[test]
fn store_in_use_under_writer() {
    let homes = Homes::new();
    let writer = create_store(&homes.data);
    let dir = store_dir(&homes.data);
    assert!(dir.join("store.db-wal").exists());
    assert!(dir.join("store.db-shm").exists());
    let shm = fs::read(dir.join("store.db-shm")).unwrap();
    for mode in [Mode::Quick, Mode::Full] {
        let output = homes.check(mode);
        let finding = finding(&output, "store.in_use", Severity::Info);
        assert_eq!(finding.causes()[0].code, "not_checked_in_use");
        assert_eq!(
            finding.causes()[0].module.as_deref(),
            Some("cortexkit-doctor")
        );
        absent(&output, "store.corrupt");
        absent(&output, "catalog.first_release_pending");
        assert_eq!(fs::read(dir.join("store.db-shm")).unwrap(), shm);
    }
    drop(writer);
}

#[test]
fn store_with_only_a_wal_header_is_checked_without_changing_files() {
    let homes = Homes::new();
    drop(create_store(&homes.data));
    let dir = store_dir(&homes.data);
    let wal = dir.join("store.db-wal");
    let header = [0; 32];
    fs::write(&wal, header).unwrap();
    let output = homes.check(Mode::Quick);
    finding(&output, "catalog.first_release_pending", Severity::Info);
    absent(&output, "store.in_use");
    assert_eq!(fs::read(wal).unwrap(), header);
    assert!(!dir.join("store.db-shm").exists());
}

#[test]
fn store_ahead_by_header_or_migration_chain() {
    for by_header in [true, false] {
        let homes = Homes::new();
        drop(create_store(&homes.data));
        let connection = Connection::open(store_dir(&homes.data).join("store.db")).unwrap();
        let newer = MIGRATIONS.last().unwrap().version + 1;
        if by_header {
            connection
                .pragma_update(None, "user_version", newer)
                .unwrap();
        } else {
            connection
                .execute(
                    "INSERT INTO cortexkit_schema_version VALUES ('catalog', ?1, 0)",
                    [newer],
                )
                .unwrap();
        }
        drop(connection);
        let output = homes.check(Mode::Quick);
        assert!(finding(&output, "store.ahead", Severity::Error)
            .summary()
            .contains("Run `ck upgrade`"));
        absent(&output, "catalog.first_release_pending");
    }
}

#[test]
fn legacy_settings_do_not_change_doctor_findings() {
    let homes = Homes::new();
    let before = homes.check(Mode::Quick);
    let path = settings_path(&homes.config);
    for document in [
        r#"{"source":{"mode":"store","url":"https://example.test/"}}"#,
        r#"{/* old */ "source":{"mode":"models_dev"}}"#,
        "{ /* unfinished",
    ] {
        fs::write(&path, document).unwrap();
        assert_eq!(homes.check(Mode::Quick).findings(), before.findings());
    }
}

#[test]
fn catalog_first_release_pending() {
    let homes = Homes::new();
    drop(create_store(&homes.data));
    let output = homes.check(Mode::Quick);
    assert!(
        finding(&output, "catalog.first_release_pending", Severity::Info)
            .summary()
            .contains("starting up")
    );
    absent(&output, "catalog.stale");
}

#[test]
fn catalog_stale_uses_last_applied_release() {
    let homes = Homes::new();
    drop(create_store(&homes.data));
    let dir = store_dir(&homes.data);
    write_descriptor(&dir);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let old = now - 25 * 60 * 60 * 1000;
    let insert = |release, applied_at| {
        let connection = Connection::open(dir.join("store.db")).unwrap();
        connection
            .execute(
                "INSERT INTO store_release (release, state_hash, curation_hash, applied_at_ms)
             VALUES (?1, ?2, ?2, ?3)",
                (release, "0".repeat(64), applied_at),
            )
            .unwrap();
    };
    insert(3_i64, old);
    let output = homes.check(Mode::Quick);
    let stale = finding(&output, "catalog.stale", Severity::Warning);
    assert!(stale.evidence().iter().any(
        |e| e.name() == "applied_at_ms" && e.value() == &EvidenceValue::TimestampMs(old as u64)
    ));
    absent(&output, "catalog.first_release_pending");
    insert(4, now);
    assert!(homes.check(Mode::Quick).findings().is_empty());
}

#[test]
fn catalog_clock_behind_the_newest_signed_change() {
    let homes = Homes::new();
    drop(create_store(&homes.data));
    let dir = store_dir(&homes.data);
    write_descriptor(&dir);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let execute = |sql: &str, at: i64| {
        let connection = Connection::open(dir.join("store.db")).unwrap();
        connection.execute(sql, [at]).unwrap();
    };
    execute(
        "INSERT INTO store_release (release, state_hash, curation_hash, applied_at_ms)
         VALUES (1, printf('%064d', 0), printf('%064d', 0), ?1)",
        now,
    );
    let observe = |at: i64| {
        execute(
            "INSERT INTO observation (source, observed_at_ms, outcome)
             VALUES ('models.dev', ?1, 'changed')",
            at,
        );
    };
    observe(now + 5 * 60_000);
    assert!(homes.check(Mode::Quick).findings().is_empty());
    let ahead = now + 48 * 60 * 60_000;
    observe(ahead);
    let output = homes.check(Mode::Quick);
    let behind = finding(&output, "catalog.clock_behind", Severity::Warning);
    assert!(behind.summary().contains("Set the clock"));
    assert_eq!(
        behind.evidence()[0].value(),
        &EvidenceValue::TimestampMs(ahead as u64)
    );
}

#[test]
fn backup_descriptor_missing_or_unreadable() {
    use fusiform_module::enrollment::CATALOG_FILE_NAME;
    let homes = Homes::new();
    drop(create_store(&homes.data));
    let dir = store_dir(&homes.data);
    let output = homes.check(Mode::Quick);
    finding(&output, "backup.descriptor_missing", Severity::Warning);
    fs::create_dir(dir.join(CATALOG_FILE_NAME)).unwrap();
    let output = homes.check(Mode::Quick);
    finding(&output, "backup.descriptor_missing", Severity::Warning);
    fs::remove_dir(dir.join(CATALOG_FILE_NAME)).unwrap();
    write_descriptor(&dir);
    absent(&homes.check(Mode::Quick), "backup.descriptor_missing");
}

#[test]
fn rates_checkpoint_is_optional_but_invalid_contents_are_reported() {
    use fusiform_module::rates_checkpoint::FILE_NAME;
    let homes = Homes::new();
    drop(create_store(&homes.data));
    let path = store_dir(&homes.data).join(FILE_NAME);
    let id = "rates.checkpoint_unreadable";
    absent(&homes.check(Mode::Quick), id);
    fs::write(&path, "{").unwrap();
    let output = homes.check(Mode::Quick);
    let warning = finding(&output, id, Severity::Warning);
    assert!(warning.evidence().iter().any(|e| matches!(
        e.value(), EvidenceValue::Path { path: reported, .. } if Path::new(reported) == path
    )));
    fs::write(
        &path,
        serde_json::json!({
            "build_revision":"a".repeat(40), "catalog_version": 2000, "rates_version": 1000,
        })
        .to_string(),
    )
    .unwrap();
    absent(&homes.check(Mode::Quick), id);
}

#[test]
fn store_legacy_moved_names_the_archive() {
    let homes = Homes::new();
    drop(create_store(&homes.data));
    let dir = store_dir(&homes.data);
    fs::write(dir.join("store.models-dev-20240711T010203Z.db-wal"), []).unwrap();
    absent(&homes.check(Mode::Quick), "store.legacy_moved");
    let archive = dir.join(ARCHIVE);
    fs::copy(dir.join("store.db"), &archive).unwrap();
    let output = homes.check(Mode::Quick);
    let moved = finding(&output, "store.legacy_moved", Severity::Info);
    assert!(moved
        .evidence()
        .iter()
        .any(|e| matches!(e.value(), EvidenceValue::Path { path, .. }
        if Path::new(path) == archive)));
    assert!(moved.summary().contains("delete"));
}

#[test]
fn store_corrupt_requires_full_check() {
    use std::io::{Seek, SeekFrom, Write};

    let homes = Homes::new();
    drop(create_store(&homes.data));
    let path = store_dir(&homes.data).join("store.db");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE TABLE damaged (value BLOB); INSERT INTO damaged VALUES (zeroblob(20));",
    )
    .unwrap();
    let page: i64 = conn
        .query_row(
            "SELECT rootpage FROM sqlite_schema WHERE name = 'damaged'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let size: i64 = conn
        .pragma_query_value(None, "page_size", |row| row.get(0))
        .unwrap();
    drop(conn);
    let mut file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.seek(SeekFrom::Start(u64::try_from((page - 1) * size).unwrap()))
        .unwrap();
    file.write_all(&[0]).unwrap();
    drop(file);

    absent(&homes.check(Mode::Quick), "store.corrupt");
    let output = homes.check(Mode::Full);
    finding(&output, "catalog.first_release_pending", Severity::Info);
    let corrupt = finding(&output, "store.corrupt", Severity::Error);
    assert!(corrupt.summary().contains("move store.db aside"));
    assert!(corrupt.summary().contains("grades are lost"));
}

#[test]
fn check_is_read_only_and_finishes_inside_quick_budget() {
    let homes = Homes::new();
    drop(create_store(&homes.data));
    let dir = store_dir(&homes.data);
    let path = dir.join("store.db");
    let bytes = fs::read(&path).unwrap();
    let assert_unchanged = || {
        assert!(!dir.join("store.db-wal").exists());
        assert!(!dir.join("store.db-shm").exists());
        assert!(fs::read(&path).unwrap() == bytes);
    };
    assert_unchanged();
    let start = Instant::now();
    homes.check(Mode::Quick);
    assert!(start.elapsed() < Duration::from_secs(10));
    assert_unchanged();
    let full = homes.check(Mode::Full);
    absent(&full, "store.corrupt");
    assert_unchanged();
}

// Unix mode bits deny writes to both the database and its directory. On Windows
// the read-only attribute on a directory does not prevent creating sidecars.
#[cfg(unix)]
#[test]
fn quick_and_full_checks_work_without_write_permissions() {
    use std::{io::ErrorKind, os::unix::fs::PermissionsExt};

    struct RestoreDirectoryPermissions(PathBuf, fs::Permissions);

    impl Drop for RestoreDirectoryPermissions {
        fn drop(&mut self) {
            // Let the scratch directory clean itself up, even if a check fails.
            let _ = fs::set_permissions(&self.0, self.1.clone());
        }
    }

    let homes = Homes::new();
    drop(create_store(&homes.data));
    let dir = store_dir(&homes.data);
    write_descriptor(&dir);
    let db = dir.join("store.db");
    let permissions = fs::metadata(&dir).unwrap().permissions();
    let _restore = RestoreDirectoryPermissions(dir.clone(), permissions);
    fs::set_permissions(&db, fs::Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
    assert_eq!(
        fs::OpenOptions::new()
            .write(true)
            .open(db)
            .unwrap_err()
            .kind(),
        ErrorKind::PermissionDenied,
        "the fixture must deny database writes, even in the test environment",
    );

    for mode in [Mode::Quick, Mode::Full] {
        let output = homes.check(mode);
        assert_eq!(output.findings().len(), 1);
        finding(&output, "catalog.first_release_pending", Severity::Info);
    }
}

#[test]
fn declares_doctor_capability() {
    let manifest = fusiform_module::manifest_json();
    assert!(manifest["capabilities"]["provides"]
        .as_array()
        .unwrap()
        .iter()
        .any(|value| value == "doctor/v1"));
}

struct DoctorAdapter;

impl Adapter for DoctorAdapter {
    fn program(&self) -> &Path {
        Path::new(PROGRAM)
    }

    fn seed(&mut self, data: &Path, _config: &Path) -> std::io::Result<()> {
        drop(create_store(data));
        write_descriptor(&store_dir(data));
        Ok(())
    }
}

#[test]
fn doctor_conformance() {
    let results = cortexkit_doctor_conformance::run(&mut DoctorAdapter);
    for rule in [
        "output.valid",
        "check.read_only",
        "check.full",
        "check.unasked_members",
        "manifest.valid",
        "manifest.digest",
        "cli.help",
    ] {
        let result = results.iter().find(|r| r.name == rule).unwrap();
        assert_eq!(result.outcome, Outcome::Passed, "{rule}");
    }
    for result in results.iter().filter(|r| r.name.starts_with("fix.")) {
        assert!(
            matches!(result.outcome, Outcome::Skipped { .. }),
            "{result:?}"
        );
    }
}

// The doctor runner passes canonical homes. On Windows those are verbatim
// `\\?\C:\...` paths, in which `/` is not a separator, so a store path joined
// with `/` or an escaped `\` in the SQLite URI fails as a check error.
#[test]
fn check_reads_a_store_under_canonical_homes() {
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().canonicalize().unwrap();
    let data = root.join("data");
    let config = root.join("config");
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&config).unwrap();
    DoctorAdapter.seed(&data, &config).unwrap();
    for args in [
        &["doctor", "check", "--json"][..],
        &["doctor", "check", "--full", "--json"][..],
    ] {
        let out = std::process::Command::new(PROGRAM)
            .args(args)
            .env_clear()
            .env("XDG_DATA_HOME", &data)
            .env("XDG_CONFIG_HOME", &config)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {:?}", out.status);
        let output = CheckOutput::decode(&out.stdout).unwrap();
        finding(&output, "catalog.first_release_pending", Severity::Info);
    }
}
