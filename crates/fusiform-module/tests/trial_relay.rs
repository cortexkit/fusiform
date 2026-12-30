#![cfg(feature = "trial-key-list")]

use std::{
    fs,
    io::{Read, Write},
    net::TcpStream,
    process::{Child, Command, Stdio},
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};

use serde_json::{json, Value};

const ADDRESS: &str = "127.0.0.1:8799";
const CATALOG: &str = "/.well-known/cortexkit-keys.json";
const DAEMON: &str = "/daemon/cortexkit-keys.json";
static PORT: Mutex<()> = Mutex::new(());

struct Trial(tempfile::TempDir);

impl Trial {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn command(&self, arg: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_trial-relay"));
        command
            .arg(arg)
            .env("TRIAL_RELAY_STATE", self.0.path().join("relay.json"));
        command
    }

    fn run(&self, arg: &str) -> Vec<u8> {
        let output = self.command(arg).output().unwrap();
        assert!(
            output.status.success(),
            "trial-relay {arg}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    fn state(&self) -> Value {
        serde_json::from_slice(&fs::read(self.0.path().join("relay.json")).unwrap()).unwrap()
    }

    fn serve(&self) -> RunningRelay {
        let mut relay = RunningRelay(self.command("serve").stdout(Stdio::null()).spawn().unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        while TcpStream::connect(ADDRESS).is_err() {
            assert!(relay.0.try_wait().unwrap().is_none(), "relay exited");
            assert!(Instant::now() < deadline, "relay didn't start");
            thread::sleep(Duration::from_millis(10));
        }
        relay
    }
}

struct RunningRelay(Child);

impl Drop for RunningRelay {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn get(path: &str) -> String {
    let mut stream = TcpStream::connect(ADDRESS).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(stream, "GET {path} HTTP/1.1\r\nHost: {ADDRESS}\r\n\r\n").unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (headers, body) = response.split_once("\r\n\r\n").unwrap();
    assert!(headers.starts_with("HTTP/1.1 200 "), "{path}: {headers}");
    body.into()
}

fn document(envelope: &str) -> Value {
    let signed: Value = serde_json::from_str(envelope).unwrap();
    serde_json::from_str(signed["document"].as_str().unwrap()).unwrap()
}

fn assert_other_keys(document: &Value) {
    let keys = document["keys"].as_array().unwrap();
    for (id, purpose, public_key) in [
        (
            "account-key-1",
            "account-key",
            "ce86d5c87a98ee0bbaa54f6803c2ddf0461f24d9377fe54106a2ecd82e5cf871",
        ),
        (
            "root-1",
            "catalog-root",
            "1e5d2c254ad14a6c8a05849cf02a6fe31cfeb70910fb637ac4f9ecec62bcd087",
        ),
        (
            "63fbdbd2c7719ee6",
            "harness-versions",
            "9c4a425c40f19443aeac4104dbbfdffe922c82648a08abc6c32360a648928544",
        ),
        (
            "cerebellum-peer-1",
            "peer-check",
            "10ff8037f90fef8b0323ec912e8978882db80677776d52d001384ff6f820f6b4",
        ),
        (
            "publisher-root-1",
            "publisher-cert",
            "8af2a8e892d79d2aa52981342f0b451ff5fb54c4e3da42389c12691fcb0a9e25",
        ),
        (
            "release-index-1",
            "release-index",
            "abee088dcc7cc2a0ddcf979ae75b58437fb50c8a0f931306b6f9db055d676897",
        ),
    ] {
        let matching: Vec<_> = keys.iter().filter(|key| key["key_id"] == id).collect();
        assert_eq!(matching.len(), 1, "key {id}");
        assert_eq!(
            *matching[0],
            json!({
                "key_id": id, "purpose": purpose, "public_key": public_key, "state": "active"
            })
        );
    }
}

#[test]
fn signed_lists_carry_the_other_published_keys() {
    let trial = Trial::new();
    for command in ["verified", "withdrawn", "reset"] {
        trial.run(command);
        assert_other_keys(&document(trial.state()["list"].as_str().unwrap()));
    }
}

#[test]
fn first_list_is_byte_identical_to_the_first_served_list() {
    let _port = PORT.lock().unwrap_or_else(|error| error.into_inner());
    let trial = Trial::new();
    let first = trial.run("first-list");
    let _relay = trial.serve();
    assert_eq!(first, get(CATALOG).as_bytes());
    assert_eq!(first, get(DAEMON).as_bytes());
    assert_eq!(document(std::str::from_utf8(&first).unwrap())["seq"], 1);
    trial.run("withdrawn");
    assert_eq!(first, trial.run("first-list"));
}

#[test]
fn withdrawn_daemon_changes_only_the_daemon_path() {
    let _port = PORT.lock().unwrap_or_else(|error| error.into_inner());
    let trial = Trial::new();
    trial.run("verified");
    let _relay = trial.serve();
    let before = get(CATALOG);
    let head = trial.state()["head"].clone();
    trial.run("withdrawn-daemon");
    assert_eq!(get(CATALOG), before);
    assert_eq!(trial.state()["head"], head);
    let daemon = document(&get(DAEMON));
    assert!(daemon["seq"].as_u64().unwrap() > document(&before)["seq"].as_u64().unwrap());
    let model_key = daemon["keys"]
        .as_array()
        .unwrap()
        .iter()
        .find(|key| key["key_id"] == "models-1")
        .unwrap();
    assert_eq!(model_key["state"], "compromised");
    assert!(model_key.get("cutoff").is_none());
    assert_other_keys(&daemon);

    let daemon_before = get(DAEMON);
    assert!(!trial.command("verified").output().unwrap().status.success());
    assert_eq!(get(DAEMON), daemon_before);
    assert_eq!(get(CATALOG), before);

    trial.run("withdrawn");
    let shared = get(DAEMON);
    assert_eq!(get(CATALOG), shared);
    let shared_seq = document(&shared)["seq"].as_u64().unwrap();
    assert!(shared_seq > daemon["seq"].as_u64().unwrap());

    trial.run("reset");
    assert_eq!(get(CATALOG), get(DAEMON));
    trial.run("withdrawn-daemon");
    let daemon_seq = document(&get(DAEMON))["seq"].as_u64().unwrap();
    assert!(daemon_seq > shared_seq);
    trial.run("reset");
    let shared = get(DAEMON);
    assert_eq!(get(CATALOG), shared);
    assert!(document(&shared)["seq"].as_u64().unwrap() > daemon_seq);
}
