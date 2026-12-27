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

/// Ends the server when it gets this in place of a request. A test that makes one
/// server per case would run out of threads on macOS otherwise.
pub(in crate::store_poll) const STOP: &str = "STOP\n";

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
            if line == STOP {
                break;
            }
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
            // End the connection without a reply, or let a test advertise
            // more bytes than the connection will deliver.
            if reply.status == 0 {
                continue;
            }
            let length = if reply
                .headers
                .lines()
                .any(|line| line.starts_with("Content-Length:"))
            {
                String::new()
            } else {
                format!("Content-Length: {}\r\n", reply.body.len())
            };
            let _ = write!(
                connection,
                "HTTP/1.1 {} test\r\nContent-Type: application/json\r\n{length}{}Connection: close\r\n\r\n",
                reply.status, reply.headers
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

/// The lists of one computer, and what it saves of them.
struct Computer {
    reader: Reader,
    lists: Lists,
    worker: ApplyWorker,
}

impl Computer {
    fn new(url: &Url, root: TrustRoot) -> Self {
        Self::with(url, root, None, &KeyState::default())
    }

    fn with(url: &Url, root: TrustRoot, bundled: Option<Vec<u8>>, saved: &KeyState) -> Self {
        let mut lists = Lists::new(root, bundled);
        lists.load(saved);
        Self {
            reader: Reader::new(url).unwrap(),
            lists,
            worker: ApplyWorker::default(),
        }
    }

    async fn fetch(&mut self) -> Result<Taken, String> {
        let progress: Progress = Arc::new(|_| {});
        let fetched = self.reader.fetch(&mut self.lists, &self.worker, &progress);
        fetched.await
    }

    fn newest(&self) -> &VerifiedKeyList {
        self.lists.newest().expect("a list")
    }
}

#[tokio::test]
async fn fleet_reader_drives_shared_vectors_through_http_and_the_saved_state() {
    let all = vectors();
    let envelopes = all["envelopes"].as_object().unwrap();
    let envelope = |name: &str| text(&envelopes[name]).as_bytes();
    let trust = root(&all["trust"]);
    let group = |name: &str| all[name].as_array().unwrap();
    let (url, replies, _) = http();

    let mut verified = BTreeMap::new();
    assert_eq!(group("checks").len(), envelopes.len());
    for case in group("checks") {
        let name = text(&case["name"]);
        serve_list(&replies, envelope(name));
        let mut computer = Computer::new(&url, trust.clone());
        let result = computer.fetch().await;
        if case["expected"] == "valid" {
            assert_eq!(result, Ok(Taken::Newest), "{name}");
            let list = computer.newest().clone();
            assert_eq!(list.document_digest_hex(), text(&case["sha256"]), "{name}");
            assert_eq!(list.envelope_bytes(), envelope(name), "{name}");
            assert!(verified.insert(name, list).is_none());
        } else {
            assert!(result.is_err(), "{name}");
        }
    }
    for case in group("transitions") {
        let (previous, next) = (text(&case["previous"]), text(&case["candidate"]));
        let mut computer = Computer::new(&url, trust.clone());
        serve_list(&replies, envelope(previous));
        computer.fetch().await.unwrap();
        let old = *computer.newest().document_digest();
        serve_list(&replies, envelope(next));
        let verdict = match computer.fetch().await {
            Ok(Taken::Newest) if *computer.newest().document_digest() == old => "same",
            Ok(Taken::Newest) => "advance",
            Ok(Taken::Older | Taken::Contradicts(_)) | Err(_) => "reject",
        };
        assert_eq!(case["reader"], verdict, "{previous} -> {next}");
        let retained = envelope(if verdict == "advance" { next } else { previous });
        assert_eq!(computer.newest().envelope_bytes(), retained);
        // The next start reads the same list, and the rival if there is one.
        let saved = computer.lists.state();
        let restarted = Computer::with(&url, trust.clone(), None, &saved);
        assert_eq!(restarted.lists.state(), saved);
        assert_eq!(restarted.newest().envelope_bytes(), retained);
    }
    // The lists used by lookup vectors came through the same path as the poller's.
    // Only Models is consumed by the module.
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
        let mut saved = KeyState::default();
        let mut known = 0;
        if case["known"] == true {
            let stored = case["stored"].as_str().unwrap_or("one");
            let list = envelopes[stored].as_str().map(str::to_owned);
            known = verified.get(stored).map_or(1, VerifiedKeyList::seq);
            saved = KeyState {
                root_id: trust.key_id.clone(),
                list_seq: known,
                list: list.filter(|_| !case["stored"].is_null()),
                rival: None,
                refuted: Vec::new(),
            };
        }
        let bundle = envelope(text(&case["bundle"])).to_vec();
        let computer = Computer::with(&url, trust.clone(), Some(bundle), &saved);
        if case["expected"] == "local_state_damaged" {
            // A missing or damaged copy leaves only the bundled list. The poller
            // compares that one with the sequence that was saved beside it.
            let newest = computer.lists.newest();
            assert!(newest.is_none_or(|list| list.seq() <= known), "{case}");
        } else {
            let expected = envelope(text(&case["expected"]));
            assert_eq!(computer.newest().envelope_bytes(), expected, "{case}");
        }
    }
    for case in group("roots") {
        serve_list(&replies, envelope(text(&case["list"])));
        let error = Computer::new(&url, root(&case["trust"]))
            .fetch()
            .await
            .unwrap_err();
        if case["expected"] != "reject" {
            assert!(error.ends_with(text(&case["expected"])), "{case}: {error}");
        }
    }
}

#[tokio::test]
async fn fleet_refresh_accepts_304_only_for_the_verified_copy() {
    let (url, replies, requests) = http();
    let all = vectors();
    let trust = root(&all["trust"]);
    let path = format!("/{PATH}");
    let envelope = text(&all["envelopes"]["one"]).as_bytes();
    let tag = test_etag(envelope);
    let reply = |status: u16, headers: String, body: &[u8]| {
        let body = body.to_vec();
        let response = Response {
            status,
            headers,
            body,
        };
        replies.lock().unwrap().insert(path.clone(), response);
    };
    let mut computer = Computer::new(&url, trust.clone());

    reply(304, format!("ETag: {tag}\r\n"), b"");
    assert!(computer.fetch().await.unwrap_err().contains("304"));
    let other = Response::envelope(envelope);
    replies.lock().unwrap().insert("/other".into(), other);
    reply(302, "Location: /other\r\n".into(), b"");
    assert!(computer.fetch().await.unwrap_err().contains("HTTP 302"));
    reply(200, format!("ETag: W/{tag}\r\n"), envelope);
    assert!(computer.fetch().await.unwrap_err().contains("strong ETag"));
    assert!(computer.lists.newest().is_none());
    assert!(requests
        .lock()
        .unwrap()
        .iter()
        .all(|request| *request == (path.clone(), None)));

    serve_list(&replies, envelope);
    computer.fetch().await.unwrap();
    reply(304, "ETag: \"wrong\"\r\n".into(), b"");
    let error = computer.fetch().await.unwrap_err();
    assert!(error.contains("matching verified ETag"));

    // A restarted module asks with the tag of its saved copy.
    reply(304, format!("ETag: {tag}\r\n"), b"");
    let mut saved = computer.lists.state();
    let mut restarted = Computer::with(&url, trust.clone(), None, &saved);
    requests.lock().unwrap().clear();
    assert_eq!(restarted.fetch().await, Ok(Taken::Newest));
    assert_eq!(*requests.lock().unwrap(), [(path, Some(tag))]);
    // A damaged copy is not vouched for by its own tag.
    saved.list = Some("{".into());
    let mut damaged = Computer::with(&url, trust, None, &saved);
    requests.lock().unwrap().clear();
    let error = damaged.fetch().await.unwrap_err();
    assert!(error.contains("304 without a matching"));
    assert_eq!(requests.lock().unwrap()[0].1, None);
}
