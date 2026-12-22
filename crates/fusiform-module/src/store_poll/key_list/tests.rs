use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    sync::{Arc, Mutex},
};

use cortexkit_trust::{CatalogKind, HistoryEvidence, Purpose};
use fusiform_release::{sha256, VerifyingKey};
use serde_json::Value;

use super::*;

#[derive(Clone)]
pub(in crate::store_poll) struct Response {
    pub status: u16,
    pub headers: String,
    pub body: Vec<u8>,
}

impl Response {
    fn envelope(bytes: &[u8]) -> Self {
        Self {
            status: 200,
            headers: format!("ETag: {}\r\n", test_etag(bytes)),
            body: bytes.to_vec(),
        }
    }
}

pub(in crate::store_poll) type Requests = Arc<Mutex<Vec<(String, Option<String>)>>>;
pub(in crate::store_poll) type Replies = Arc<Mutex<BTreeMap<String, Response>>>;

pub(in crate::store_poll) fn http() -> (Url, Replies, Requests) {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = Url::parse(&format!("http://{}/", server.local_addr().unwrap())).unwrap();
    let replies = Replies::default();
    let requests = Requests::default();
    let (files, log) = (Arc::clone(&replies), Arc::clone(&requests));
    std::thread::spawn(move || {
        for connection in server.incoming() {
            let mut connection = connection.unwrap();
            let mut input = BufReader::new(&connection);
            let mut line = String::new();
            input.read_line(&mut line).unwrap();
            let path = line.split_whitespace().nth(1).unwrap().to_owned();
            let mut conditional = None;
            loop {
                line.clear();
                if input.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("if-none-match") {
                        conditional = Some(value.trim().to_owned());
                    }
                }
            }
            log.lock().unwrap().push((path.clone(), conditional));
            let reply = files
                .lock()
                .unwrap()
                .get(&path)
                .cloned()
                .unwrap_or(Response {
                    status: 404,
                    headers: String::new(),
                    body: Vec::new(),
                });
            let _ = write!(
                connection,
                "HTTP/1.1 {} test\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{}Connection: close\r\n\r\n",
                reply.status, reply.body.len(), reply.headers
            );
            let _ = connection.write_all(&reply.body);
        }
    });
    (url, replies, requests)
}

fn vectors() -> Value {
    serde_json::from_slice(include_bytes!("../fixtures/fleet-keys-v1.json")).unwrap()
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

fn root(trust: &Value) -> TrustRoot {
    TrustRoot {
        key_id: text(&trust["key_id"]).into(),
        public_key: VerifyingKey::from_bytes(&bytes(&trust["public_key"])).unwrap(),
    }
}

fn bytes<const N: usize>(value: &Value) -> [u8; N] {
    hex::decode(text(value)).unwrap().try_into().unwrap()
}

fn test_etag(bytes: &[u8]) -> String {
    format!("\"{}\"", sha256(bytes))
}

fn evidence(e: &Value) -> HistoryEvidence {
    if let Some(seq) = e["seq"].as_u64() {
        HistoryEvidence::HarnessOrPolicy {
            seq,
            sha256: bytes(&e["sha256"]),
        }
    } else if let Some(release) = e["release"].as_u64() {
        HistoryEvidence::ModelCheckpoint {
            release,
            state_hash: bytes(&e["state_hash"]),
            snapshot_sha256: bytes(&e["snapshot_sha256"]),
            history_sha256: bytes(&e["history_sha256"]),
        }
    } else {
        HistoryEvidence::CatalogRecord {
            kind: CatalogKind::from_name(text(&e["kind"])).unwrap(),
            sha256: bytes(&e["sha256"]),
        }
    }
}

pub(in crate::store_poll) fn serve_list(replies: &Replies, bytes: &[u8]) {
    replies
        .lock()
        .unwrap()
        .insert(format!("/{PATH}"), Response::envelope(bytes));
}

impl Reader {
    /// What a poll does with a list that withdraws nothing.
    async fn refresh(&self, worker: &ApplyWorker) -> Result<VerifiedKeyList, String> {
        let list = self.fetch(worker, &(Arc::new(|_| {}) as Progress)).await?;
        self.local.save(&list)?;
        Ok(list)
    }
}

#[tokio::test]
async fn fleet_reader_drives_shared_vectors_through_http_and_file_store() {
    let all = vectors();
    let envelopes = all["envelopes"].as_object().unwrap();
    let envelope = |name: &str| text(&envelopes[name]).as_bytes();
    let trust = root(&all["trust"]);
    let group = |name: &str| all[name].as_array().unwrap();
    let (url, replies, _) = http();
    let worker = ApplyWorker::default();
    let start = |dir: &tempfile::TempDir, root| {
        Reader::new(&url, root, None, &dir.path().join("store.db")).unwrap()
    };

    let mut verified = BTreeMap::new();
    assert_eq!(group("checks").len(), envelopes.len());
    for case in group("checks") {
        let name = text(&case["name"]);
        let dir = tempfile::tempdir().unwrap();
        serve_list(&replies, envelope(name));
        let result = start(&dir, trust.clone()).refresh(&worker).await;
        if case["expected"] == "valid" {
            let list = result.unwrap_or_else(|error| panic!("{name}: {error}"));
            assert_eq!(list.document_digest_hex(), text(&case["sha256"]), "{name}");
            assert_eq!(list.envelope_bytes(), envelope(name), "{name}");
            assert!(verified.insert(name, list).is_none());
        } else {
            assert!(result.is_err(), "{name}");
        }
    }
    for case in group("transitions") {
        let (previous, next) = (text(&case["previous"]), text(&case["candidate"]));
        let dir = tempfile::tempdir().unwrap();
        let reader = start(&dir, trust.clone());
        serve_list(&replies, envelope(previous));
        let old = reader.refresh(&worker).await.unwrap();
        serve_list(&replies, envelope(next));
        let got = reader.refresh(&worker).await;
        let verdict = match got {
            Ok(list) if list.document_digest() == old.document_digest() => "same",
            Ok(_) => "advance",
            Err(_) => "reject",
        };
        assert_eq!(case["reader"], verdict, "{previous} -> {next}");
        let retained = envelope(if verdict == "advance" { next } else { previous });
        let saved = start(&dir, trust.clone()).local.newest().unwrap().unwrap();
        assert_eq!(saved.list.envelope_bytes(), retained);
    }
    // The lists used by lookup vectors came through the same HTTP and durable
    // acceptance path as the poller. Only Models is consumed by the module.
    for case in group("lookups") {
        let list = &verified[text(&case["list"])];
        let purpose = Purpose::from_name(text(&case["purpose"]));
        let kid = text(&case["key_id"]);
        let document: Value = serde_json::from_slice(list.document_bytes()).unwrap();
        let cutoff = document["keys"]
            .as_array()
            .unwrap()
            .iter()
            .find(|key| key["purpose"] == purpose.as_str() && key["key_id"] == kid)
            .and_then(|key| key.get("cutoff"))
            .map(|value| if value.is_array() { &value[0] } else { value });
        let authority = if list.for_new(&purpose, kid).is_ok() {
            "active"
        } else if !matches!(purpose, Purpose::Other(_))
            && cutoff.is_some_and(|c| list.for_history(&purpose, kid, &evidence(c)).is_ok())
        {
            "history"
        } else if purpose == Purpose::PeerCheck && list.for_installed_peer(kid).is_ok() {
            "installed-peer"
        } else {
            "deny"
        };
        assert_eq!(case["result"], authority, "{case}");
    }
    for case in group("uses") {
        let list = &verified[text(&case["list"])];
        let purpose = Purpose::from_name(text(&case["purpose"]));
        let kid = text(&case["key_id"]);
        let got = match text(&case["use"]) {
            "new" => list.for_new(&purpose, kid),
            "history" => list.for_history(&purpose, kid, &evidence(&case["evidence"])),
            "installed-peer" => list.for_installed_peer(kid),
            _ => panic!("{case}"),
        };
        let verdict = got.map_or_else(|why| why.to_string(), |_| "allow".into());
        assert_eq!(case["expected"], verdict, "{case}");
    }
    for case in group("storage") {
        let dir = tempfile::tempdir().unwrap();
        let disk = dir.path().join(FILE);
        let mut known = 0;
        if case["known"] == true {
            let stored = case["stored"].as_str().unwrap_or("one");
            let valid = verified.contains_key(stored);
            serve_list(&replies, envelope(if valid { stored } else { "one" }));
            let reader = start(&dir, trust.clone());
            known = reader.refresh(&worker).await.unwrap().seq();
            if !valid {
                let list = text(&envelopes[stored]);
                let saved = serde_json::json!({"root_id": trust.key_id, "list": list});
                std::fs::write(&disk, saved.to_string()).unwrap();
            }
            if case["stored"].is_null() {
                std::fs::remove_file(&disk).unwrap();
            }
        }
        let bundle = envelope(text(&case["bundle"])).to_vec();
        let store = dir.path().join("store.db");
        let restarted = Reader::new(&url, trust.clone(), Some(bundle), &store).unwrap();
        let newest = restarted.local.newest();
        if case["expected"] == "local_state_damaged" {
            // A missing file leaves only the bundled list. The poller compares
            // that one with the sequence that its records say was accepted.
            assert!(
                newest.map_or(true, |list| list.unwrap().list.seq() <= known),
                "{case}"
            );
            assert_eq!(disk.exists(), !case["stored"].is_null());
        } else {
            assert_eq!(
                newest.unwrap().unwrap().list.envelope_bytes(),
                envelope(text(&case["expected"])),
                "{case}"
            );
        }
    }
    for case in group("roots") {
        let dir = tempfile::tempdir().unwrap();
        serve_list(&replies, envelope(text(&case["list"])));
        let error = start(&dir, root(&case["trust"]))
            .refresh(&worker)
            .await
            .unwrap_err();
        if case["expected"] != "reject" {
            assert!(error.ends_with(text(&case["expected"])), "{case}: {error}");
        }
    }
}

#[tokio::test]
async fn fleet_refresh_requires_a_verified_etag_and_restarts_from_disk() {
    let (url, replies, requests) = http();
    let dir = tempfile::tempdir().unwrap();
    let all = vectors();
    let trust = root(&all["trust"]);
    let worker = ApplyWorker::default();
    let start = || Reader::new(&url, trust.clone(), None, &dir.path().join("store.db")).unwrap();
    let path = format!("/{PATH}");
    let envelope = text(&all["envelopes"]["one"]).as_bytes();
    let worker_ref = &worker;
    let reader = start();
    let not_modified = Response {
        status: 304,
        headers: format!("ETag: {}\r\n", test_etag(envelope)),
        body: Vec::new(),
    };
    replies
        .lock()
        .unwrap()
        .insert(path.clone(), not_modified.clone());
    assert!(reader
        .refresh(worker_ref)
        .await
        .unwrap_err()
        .contains("304"));
    replies
        .lock()
        .unwrap()
        .insert(path.clone(), Response::envelope(envelope));
    assert_eq!(
        reader.refresh(worker_ref).await.unwrap().envelope_bytes(),
        envelope
    );
    replies.lock().unwrap().insert(path.clone(), not_modified);
    let list = start().refresh(worker_ref).await.unwrap();
    assert_eq!(list.envelope_bytes(), envelope);
    assert_eq!(
        *requests.lock().unwrap(),
        [
            (path.clone(), None),
            (path.clone(), None),
            (path, Some(test_etag(envelope)))
        ]
    );
}

#[tokio::test]
async fn fleet_refresh_refuses_redirects_weak_tags_and_a_damaged_304_copy() {
    let (url, replies, requests) = http();
    let dir = tempfile::tempdir().unwrap();
    let all = vectors();
    let trust = root(&all["trust"]);
    let worker = ApplyWorker::default();
    let reader = Reader::new(&url, trust.clone(), None, &dir.path().join("store.db")).unwrap();
    let path = format!("/{PATH}");
    let envelope = text(&all["envelopes"]["one"]).as_bytes();
    let tag = test_etag(envelope);
    replies.lock().unwrap().extend([
        (
            path.clone(),
            Response {
                status: 302,
                headers: "Location: /other\r\n".into(),
                body: Vec::new(),
            },
        ),
        ("/other".into(), Response::envelope(envelope)),
    ]);
    assert!(reader
        .refresh(&worker)
        .await
        .unwrap_err()
        .contains("HTTP 302"));
    assert_eq!(*requests.lock().unwrap(), [(path.clone(), None)]);
    replies.lock().unwrap().insert(
        path.clone(),
        Response {
            status: 200,
            headers: format!("ETag: W/{tag}\r\n"),
            body: envelope.to_vec(),
        },
    );
    assert!(reader
        .refresh(&worker)
        .await
        .unwrap_err()
        .contains("strong ETag"));
    serve_list(&replies, envelope);
    reader.refresh(&worker).await.unwrap();
    replies.lock().unwrap().insert(
        path.clone(),
        Response {
            status: 304,
            headers: "ETag: \"wrong\"\r\n".into(),
            body: Vec::new(),
        },
    );
    assert!(reader
        .refresh(&worker)
        .await
        .unwrap_err()
        .contains("matching verified ETag"));
    replies.lock().unwrap().insert(
        path,
        Response {
            status: 304,
            headers: format!("ETag: {tag}\r\n"),
            body: Vec::new(),
        },
    );
    // A damaged copy is not vouched for by its own tag. The store has to send the
    // whole list again, which then repairs it.
    let reader = Reader::new(&url, trust, None, &dir.path().join("store.db")).unwrap();
    std::fs::write(dir.path().join(FILE), b"{").unwrap();
    requests.lock().unwrap().clear();
    assert!(reader
        .refresh(&worker)
        .await
        .unwrap_err()
        .contains("304 without a matching"));
    assert_eq!(requests.lock().unwrap()[0].1, None);
    serve_list(&replies, envelope);
    reader.refresh(&worker).await.unwrap();
    assert!(reader.local.newest().unwrap().unwrap().saved);
}
