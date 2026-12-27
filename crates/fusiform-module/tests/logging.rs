use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

use cortexkit_doctor::Manifest;
use cortexkit_log::ParsedLevel;
use fusiform_module::{enrollment, logging, signals::Signals, source::Source, MODULE_ID};
use tracing_subscriber::layer::SubscriberExt;

const PROGRAM: &str = env!("CARGO_BIN_EXE_ck-fusiform");
const MANIFEST_BYTES: &[u8] = include_bytes!("../doctor-manifest.json");

fn emit_module_lines(config_home: &Path, store_path: &Path) {
    // Legacy config file present -> INFO line about ignoring it.
    let cortexkit_config = config_home.join("cortexkit");
    fs::create_dir_all(&cortexkit_config).unwrap();
    fs::write(cortexkit_config.join("fusiform.jsonc"), "{}").unwrap();
    let _ = Source::for_module(config_home);

    // Non-store.db file name -> WARN line carrying the store path in a field.
    let signals = Signals::new();
    enrollment::write_beside_store(store_path, &signals);
}

fn find_template<'a>(manifest: &'a Manifest, body: &str) -> Option<&'a cortexkit_doctor::Template> {
    manifest
        .templates()
        .iter()
        .filter(|template| {
            let text = template.text();
            body == text
                || (body.len() > text.len()
                    && body.starts_with(text)
                    && body.as_bytes()[text.len()] == b' ')
        })
        .max_by_key(|template| template.text().len())
}

#[test]
fn module_lines_use_the_shared_format_and_known_templates() {
    let scratch = tempfile::tempdir().unwrap();
    let logs_dir = scratch.path().join("logs");
    let (layer, handle) = logging::layer_in(logs_dir.clone()).unwrap();
    assert!(!handle.fallback_active());

    let subscriber = tracing_subscriber::Registry::default().with(layer);
    let store_path = scratch.path().join("not-store.db");
    tracing::subscriber::with_default(subscriber, || {
        emit_module_lines(scratch.path(), &store_path);
    });

    let manifest = Manifest::decode(MANIFEST_BYTES).expect("checked-in manifest is valid");
    assert_eq!(manifest.module_id().as_str(), MODULE_ID);
    assert_eq!(manifest.logs().len(), 1);
    assert_eq!(manifest.logs()[0].dir(), "data");
    assert_eq!(manifest.logs()[0].glob(), "logs/*.log");
    assert_eq!(manifest.logs()[0].format(), "cortexkit-log/v1");

    let raw = fs::read_to_string(handle.path()).expect("today's segment is readable");
    let lines: Vec<&str> = raw.lines().collect();
    assert_eq!(lines.len(), 2, "expected two module lines, got: {raw}");

    let mut saw_info = false;
    let mut saw_warn = false;
    for line in lines {
        let parsed = cortexkit_log::parse_line(line).expect("line follows cortexkit-log/v1");
        assert_eq!(parsed.module_id, MODULE_ID);
        assert_eq!(parsed.logger, MODULE_ID);

        let template = find_template(&manifest, parsed.body)
            .unwrap_or_else(|| panic!("line is missing from manifest: {line}"));
        if parsed.body == "ignoring legacy fusiform.jsonc; using the official catalog" {
            assert_eq!(parsed.level, ParsedLevel::Info);
            assert!(template.fields().is_empty());
            saw_info = true;
        } else {
            assert_eq!(parsed.level, ParsedLevel::Warn);
            assert!(parsed
                .body
                .starts_with("did not write the backup enrollment descriptor"));
            // The local segment keeps the store path, but the template lists no
            // fields, so neither the path nor its field name can be published.
            assert!(parsed.body.contains(store_path.to_str().unwrap()));
            assert!(template.fields().is_empty());
            saw_warn = true;
        }
    }
    assert!(saw_info && saw_warn, "{raw}");

    // Pin exactly which field names are publishable across every template.
    let public_fields: BTreeSet<&str> = manifest
        .templates()
        .iter()
        .flat_map(|template| template.fields())
        .map(|field| field.name())
        .collect();
    assert_eq!(
        public_fields,
        BTreeSet::from([
            "count",
            "duration_ms",
            "elapsed_ms",
            "is_this_computer",
            "kind",
            "made_at_ms",
            "phase_code",
            "ran_ms",
            "shape_code",
            "tool_code",
            "waited_ms",
        ]),
        "only these non-sensitive fields may be published"
    );

    let fields_of = |text: &str| -> Vec<&str> {
        let template = manifest
            .templates()
            .iter()
            .find(|template| template.text() == text)
            .unwrap_or_else(|| panic!("template {text:?} is in the manifest"));
        template.fields().iter().map(|field| field.name()).collect()
    };
    assert_eq!(fields_of("store quick_check"), ["duration_ms"]);
    assert_eq!(
        fields_of("skipped unrecognized curation entries"),
        ["count"]
    );
    assert_eq!(fields_of("normalization"), ["count", "kind"]);
    assert_eq!(
        fields_of("slow request"),
        ["ran_ms", "shape_code", "tool_code", "waited_ms"]
    );
    assert_eq!(
        fields_of("slow request abandoned"),
        ["elapsed_ms", "phase_code", "shape_code", "tool_code"]
    );
    assert_eq!(
        fields_of("the write-ahead log of the rebuilt store shrinks later"),
        Vec::<&str>::new()
    );
}

#[test]
fn doctor_manifest_is_embedded_and_doctor_creates_no_log_files() {
    let scratch = tempfile::tempdir().unwrap();
    let output = Command::new(PROGRAM)
        .args(["doctor", "manifest"])
        .env_clear()
        .env("XDG_DATA_HOME", scratch.path())
        .env("XDG_CONFIG_HOME", scratch.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, MANIFEST_BYTES);
    assert!(output.stderr.is_empty(), "{:?}", output.stderr);
    assert!(
        !scratch.path().join("cortexkit").exists(),
        "doctor manifest must not create module data or log directories"
    );
}

fn run_with_deadline(mut command: Command) -> Output {
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ck-fusiform");
    let mut child = child;
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if child.try_wait().expect("poll ck-fusiform").is_some() {
            return child
                .wait_with_output()
                .expect("collect ck-fusiform output");
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("ck-fusiform did not exit within 20 s");
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn an_unopenable_log_folder_does_not_stop_the_module_from_starting() {
    let scratch = tempfile::tempdir().unwrap();
    let data_home = scratch.path().join("data");
    let config_home = scratch.path().join("config");
    let module_dir = data_home.join("cortexkit").join(MODULE_ID);
    fs::create_dir_all(&module_dir).unwrap();
    fs::create_dir_all(&config_home).unwrap();

    // A regular file where the logs directory would go makes opening logs/
    // fail on every OS and even for root, with no permission-bit dependence.
    let blocked_logs = module_dir.join("logs");
    fs::write(&blocked_logs, b"not a directory").unwrap();

    let (layer, handle) = logging::layer_in(PathBuf::from(&blocked_logs)).unwrap();
    assert!(handle.fallback_active());
    let subscriber = tracing_subscriber::Registry::default().with(layer);
    let store_path = module_dir.join("not-store.db");
    tracing::subscriber::with_default(subscriber, || {
        emit_module_lines(&config_home, &store_path);
    });
    assert_eq!(
        handle.swallowed_writes(),
        0,
        "fallback writes lines to stderr instead of dropping them"
    );

    let mut command = Command::new(PROGRAM);
    command
        .arg("--subc")
        .arg(scratch.path().join("missing-connection.json"))
        .env_clear()
        .env("XDG_DATA_HOME", &data_home)
        .env("XDG_CONFIG_HOME", &config_home);
    let output = run_with_deadline(command);
    let stderr = String::from_utf8(output.stderr).unwrap();

    assert_eq!(
        output.status.code(),
        Some(1),
        "expected the ordinary connection-file failure exit, stderr: {stderr}"
    );
    assert!(
        stderr.contains("log directory unavailable; falling back to stderr"),
        "expected cortexkit-log's fallback notice on stderr: {stderr}"
    );
    assert!(
        stderr.contains("Error:"),
        "module must reach daemon connection after logger init: {stderr}"
    );
    assert!(!stderr.contains("panicked"), "{stderr}");
    assert_eq!(fs::read(&blocked_logs).unwrap(), b"not a directory");
}
