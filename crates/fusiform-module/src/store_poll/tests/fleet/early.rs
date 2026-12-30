//! A new computer under a key list serves the current catalog before its history is
//! there, but only if nothing about that catalog has to be proven by the history.

use std::collections::BTreeSet;

use super::{
    super::super::{early::Conditions, model_keys::ModelKeys},
    daemon::Daemon,
    module::{folder, Outage, STATE, STORE, TRUST},
    two_versions::version,
    *,
};
use crate::{
    files::faults::{Fault, Watch},
    route::HISTORY_LOADING,
};

const BASE_FILE: &str = "/v1/history/base.json";
const HISTORY: &[u8] = br#"{"name":"catalog.history","arguments":{"provider_id":"zeta","model_id":"mini","fact_key":"model.name"}}"#;

/// A new computer. The store has a snapshot at release 2, and release 3 after it. One
/// key signed everything, and the list names it as active.
fn new_computer() -> Module {
    let mut fixture = Fixture::new(KID, KID);
    fixture.next(KID, None);
    fixture.head(2, KID);
    fixture.list(1, false, None);
    Module::start(fixture, folder())
}

/// The same after the quick start, while the history can't be loaded.
async fn early() -> (Module, CatalogTrust) {
    let mut module = new_computer();
    let base = module.take(BASE_FILE);
    assert!(module.quick().await, "{}", module.issue());
    let trust = module.assert(Verified, false, Reads::Served).await;
    assert!(!module.tick().await);
    module.assert(Verified, false, Reads::Served).await;
    assert_eq!(module.events(), [Verified]);
    module.requested();
    module.fixture.object(BASE_FILE, base);
    (module, trust)
}

impl Module {
    fn is_complete(&self) -> bool {
        self.store.has_complete_history().unwrap()
    }

    fn health(&self) -> (HealthStatus, String) {
        let report = crate::health::report(&self.signals, crate::route::now_ms());
        (report.status, report.detail.unwrap_or_default())
    }

    async fn status_reply(&self) -> Value {
        let status = request(&self.store, &self.signals, br#"{"name":"catalog.status"}"#).await;
        let HandlerOutcome::Response(bytes) = status else {
            panic!("{status:?}");
        };
        serde_json::from_slice(&bytes).unwrap()
    }

    /// The quick way was not taken, and nobody can read anything.
    async fn assert_slow(&mut self, why: &str) {
        assert!(!self.quick().await, "{why}");
        let stored = self.store.latest_store_release().unwrap();
        assert!(stored.is_none(), "{why}: {stored:?}");
        self.assert_reads_wait(why).await;
    }

    async fn assert_early(&self, release: u64) {
        self.assert_served(release).await;
        assert!(!self.is_complete());
        assert_eq!(self.vault.bytes(), None, "a record without a proof");
        self.assert_history_waits().await;
    }

    async fn assert_history_waits(&self) {
        for body in [
            HISTORY,
            br#"{"name":"catalog.get","arguments":{"at_ms":1795046400000}}"#,
            br#"{"name":"quality.grade","arguments":{"model":"mini","elo":1,"eq":1,"reason":"r","dry_run":false}}"#,
        ] {
            assert_refused(&self.store, &self.signals, body, HISTORY_LOADING).await;
        }
        assert_eq!(self.status_reply().await["history_loading"], true);
    }

    fn cause(&self) -> Option<String> {
        super::super::health_cause(&self.signals)
    }

    fn assert_only_history_is_missing(&self, at: &str) {
        let (status, detail) = self.health();
        assert_eq!(status, HealthStatus::Ok, "{at}: {detail}");
        let cause = self.cause();
        assert_eq!(cause.as_deref(), Some("price_history_delayed"), "{at}");
    }

    async fn assert_withdrawn_because(&self, why: &str) -> CatalogTrust {
        let trust = self.assert(Withdrawn, true, Reads::Withdrawn).await;
        assert!(trust.reason.contains(why), "{}", trust.reason);
        let (status, detail) = self.health();
        assert_eq!(status, HealthStatus::Degraded);
        assert!(detail.contains(&trust.reason), "{detail}");
        assert!(!detail.contains("are served"), "{detail}");
        trust
    }
}

#[tokio::test]
async fn fleet_early_catalog_is_served_and_then_proven_under_the_same_id() {
    let mut module = new_computer();
    assert!(module.quick().await, "{}", module.issue());
    assert_eq!(
        module.requested(),
        [LIST, "/v1/head", "/v1/snapshots/2", "/v1/releases/3"]
    );
    module.assert_early(3).await;
    let trust = module.public();
    assert_eq!((trust.key_list_seq, module.saved_seq()), (1, 1));
    let (status, detail) = module.health();
    assert_eq!(status, HealthStatus::Ok, "{detail}");
    assert!(detail.contains("history is still loading"), "{detail}");
    assert_eq!(module.events(), [Verified]);
    let version = module.store.catalog_version().unwrap();

    assert!(module.tick().await, "{}", module.issue());
    assert!(module.is_complete());
    module.assert_served(3).await;
    assert_eq!(module.public(), trust);
    assert!(module.events().is_empty());
    assert!(module.store.catalog_version().unwrap() > version);
    assert_eq!(module.vault.record()["trust_id"], trust.id);
    assert_eq!(module.vault.release(), 3);
    assert!(module.status_reply().await.get("history_loading").is_none());
    assert_eq!(module.health().0, HealthStatus::Ok);
    module.assert_like_a_fresh_one("in the end").await;

    // From here on it is a computer like any other.
    module.requested();
    assert!(!module.quick().await);
    assert!(module.requested().is_empty());
}

/// Counting reads the whole catalog, and the first models must not wait for that.
#[tokio::test]
async fn fleet_early_catalog_is_served_before_its_models_are_counted() {
    use std::{sync::mpsc, time::Duration};

    let mut module = new_computer();
    let signals = Arc::clone(&module.signals);
    let (count, held) = mpsc::channel::<()>();
    let (holds, is_held) = mpsc::channel();
    let holding = std::thread::spawn(move || {
        signals.hold_counts_for_tests(|| {
            holds.send(()).unwrap();
            let _ = held.recv();
        });
    });
    is_held.recv().unwrap();
    let patience = Duration::from_secs(20);
    let quick = tokio::time::timeout(patience, module.quick()).await;
    assert!(quick.expect("reads waited for the counts"));
    module.assert_early(3).await;
    assert_eq!(module.signals.model_counts(), (None, None));

    drop(count);
    holding.join().unwrap();
    let counted = tokio::time::timeout(patience, async {
        while module.signals.model_counts().0.is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    counted.await.expect("the counts arrive");
}

/// Each line of the gate, without the checks elsewhere that overlap with it.
#[test]
fn fleet_early_gate_needs_every_condition() {
    let mut fixture = Fixture::new(KID, KID);
    let keys = |fixture: &Fixture, closed: bool, cutoff| {
        let list = fixture.list(1, closed, cutoff);
        let root = TrustRoot {
            key_id: ROOT.into(),
            public_key: key(25).verifying_key(),
        };
        ModelKeys::new(cortexkit_trust::verify(&list, &root).unwrap()).unwrap()
    };
    let active = keys(&fixture, false, None);
    let retired = keys(&fixture, true, Some(fixture.cutoff_two()));
    fixture.next(KID, None);
    let [old, new] = [KID, NEW].map(|kid| BTreeSet::from([kid.to_owned()]));
    let good = || Conditions {
        store_is_new: true,
        vault_has_no_record: true,
        never_withdrawn: true,
        keys: Ok(&active),
        signers: &old,
        list_is_fresh: true,
        list_is_saved: true,
        snapshot: 3,
        has_jumps: false,
        contradiction: None,
    };
    assert_eq!(good().check(), Ok(()));
    let after_the_cutoff = Conditions {
        keys: Ok(&retired),
        signers: &new,
        ..good()
    };
    assert_eq!(after_the_cutoff.check(), Ok(()));
    for (missing, why) in [
        (
            Conditions {
                store_is_new: false,
                ..good()
            },
            "holds releases",
        ),
        (
            Conditions {
                vault_has_no_record: false,
                ..good()
            },
            "vault",
        ),
        (
            Conditions {
                never_withdrawn: false,
                ..good()
            },
            "withdrawn",
        ),
        (
            Conditions {
                keys: Err("no list"),
                ..good()
            },
            "no list",
        ),
        (
            Conditions {
                keys: Ok(&retired),
                ..good()
            },
            "is not active",
        ),
        (
            Conditions {
                list_is_fresh: false,
                ..good()
            },
            "did not confirm",
        ),
        (
            Conditions {
                list_is_saved: false,
                ..good()
            },
            "could not be saved",
        ),
        (
            Conditions {
                keys: Ok(&retired),
                signers: &new,
                snapshot: 2,
                ..good()
            },
            "not past the cutoff",
        ),
        (
            Conditions {
                has_jumps: true,
                ..good()
            },
            "does not follow",
        ),
        (
            Conditions {
                contradiction: Some("another history"),
                ..good()
            },
            "another history",
        ),
    ] {
        let error = missing.check().unwrap_err();
        assert!(error.contains(why), "{why}: {error}");
    }
}

/// The quick way and the poll after it share one answer of the vault, the daemon and the
/// model store, whatever it was. Only an installation asks for the list once more.
#[tokio::test]
async fn fleet_early_round_asks_everybody_once() {
    let started = || {
        let mut module = new_computer();
        let daemon = Daemon::new();
        module.poller.use_daemon_lists(daemon.clone());
        (module, daemon)
    };
    let lists = |module: &Module| {
        let requests = module.requested();
        requests.iter().filter(|path| *path == LIST).count()
    };

    for quick in [true, false] {
        let (mut module, daemon) = started();
        if !quick {
            module.vault.set(Some(b"another format".to_vec()));
        }
        assert_eq!(module.round().await, [quick, true], "{}", module.issue());
        assert_eq!(lists(&module), 2, "one is before the installation counts");
        assert_eq!(daemon.take_calls(), [false, false]);
        let calls = module.vault.take_calls();
        let reads = calls.iter().filter(|call| call.ends_with("get"));
        assert_eq!(reads.count(), 1);
    }

    // A failure is not asked for twice either, and the next round begins anew.
    let (mut module, daemon) = started();
    let list = module.take(LIST);
    for _ in 0..2 {
        assert_eq!(module.round().await, [false, false]);
        assert!(module.issue().contains("404"), "{}", module.issue());
        assert_eq!((lists(&module), daemon.take_calls()), (1, vec![false]));
    }
    serve_list(&module.fixture.replies, &list);
    module.vault.take_calls();
    module.vault.outage(Some(Outage::Unreachable));
    let mut module = module.restart(|_| {});
    assert_eq!(module.round().await, [false, false]);
    assert_eq!(module.vault.take_calls().len(), 1);
    assert_eq!(lists(&module), 0);
    module.vault.outage(None);
    assert_eq!(module.round().await, [true, true], "{}", module.issue());
}

/// Condition 1: the store holds no release.
#[tokio::test]
async fn fleet_early_needs_a_store_without_releases() {
    let module = Module::new(Fixture::new(KID, KID)).await;
    module.vault.set(None);
    let mut module = module.restart(|_| {});
    assert!(!module.quick().await);
    module.assert_reads_wait("rows without a record").await;
    assert!(module.tick().await, "{}", module.issue());
}

/// Condition 1: the vault says that there is no record. A record that this build can't
/// read, or a vault that does not answer, says something else.
#[tokio::test]
async fn fleet_early_needs_a_vault_that_has_no_record() {
    let mut module = new_computer();
    for outage in [
        Outage::Unreachable,
        Outage::Code("vault_locked", "transient"),
    ] {
        module.vault.outage(Some(outage));
        module.assert_slow("the vault does not answer").await;
        assert!(module.requested().is_empty());
    }
    module.vault.outage(None);
    assert!(module.quick().await, "{}", module.issue());
    module.assert_early(3).await;

    let mut module = new_computer();
    module.vault.set(Some(b"another format".to_vec()));
    module.assert_slow("an unreadable record").await;
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(3).await;

    let mut module = new_computer();
    let damaged = Outage::Code("corrupt", "permanent");
    module.vault.outage(Some(damaged));
    module.assert_slow("a damaged record").await;
}

/// Condition 1: neither trust file names a withdrawal, and both can be read.
#[tokio::test]
async fn fleet_early_needs_trust_files_without_a_withdrawal() {
    let mut withdrawn = Module::new(Fixture::new(KID, KID)).await;
    withdrawn.fixture.list(2, true, None);
    assert!(!withdrawn.tick().await);
    withdrawn.assert(Withdrawn, false, Reads::Withdrawn).await;
    for file in [TRUST, STATE] {
        for readable in [true, false] {
            let bytes = std::fs::read(withdrawn.dir.path().join(file)).unwrap();
            let mut module = new_computer().restart(|dir| {
                for file in [TRUST, STATE] {
                    let _ = std::fs::remove_file(dir.join(file));
                }
                let value: Value = if readable {
                    serde_json::from_slice(&bytes).unwrap()
                } else {
                    json!("not a trust file")
                };
                crate::files::replace_json(&dir.join(file), &value).unwrap();
            });
            // The store has reached the list that the files name.
            module.fixture.list(2, false, None);
            module.assert_slow(&format!("{file}, {readable}")).await;
        }
    }
}

/// Condition 2: a list was accepted.
#[tokio::test]
async fn fleet_early_needs_a_key_list() {
    let mut module = new_computer();
    let list = module.take(LIST);
    module.assert_slow("no list").await;
    assert_eq!(module.requested(), [LIST]);
    serve_list(&module.fixture.replies, &list);
    assert!(module.quick().await, "{}", module.issue());
}

/// Condition 3: everybody who signed what is served is active.
#[tokio::test]
async fn fleet_early_needs_active_signers() {
    // The next key confirms the head of a planned change. The rest is by the old one.
    let fixture = Fixture::new(KID, KID);
    fixture.head(2, NEW);
    fixture.list(1, true, Some(fixture.cutoff_two()));
    let mut module = Module::start(fixture, folder());
    module.assert_slow("a retired signer").await;
    assert_eq!(module.requested(), [LIST, "/v1/head"]);
    assert!(module.tick().await, "{}", module.issue());

    // One signature each is by a key that the list does not name.
    for unknown in ["snapshot", "attestation", "release"] {
        let mut fixture = Fixture::new(KID, KID);
        match unknown {
            "snapshot" => {
                fixture.next(LATER_CUTOFF_KEY, Some("2026-11-21"));
                let history = fixture.snapshot.history_attestation.clone().unwrap();
                fixture.attest(history.body, KID);
            }
            "attestation" => {
                fixture.next(KID, Some("2026-11-21"));
                let history = fixture.snapshot.history_attestation.clone().unwrap();
                fixture.attest(history.body, LATER_CUTOFF_KEY);
            }
            _ => {
                fixture.next(KID, Some("2026-11-21"));
                fixture.next(LATER_CUTOFF_KEY, None);
            }
        }
        fixture.head(3, KID);
        fixture.list(1, false, None);
        let mut module = Module::start(fixture, folder());
        module.assert_slow(unknown).await;
        assert!(module.requested().contains(&"/v1/snapshots/3".to_owned()));
    }
}

/// Condition 4: the model store sent the list in this poll. The program, the saved
/// state and the daemon can all have an old one.
#[tokio::test]
async fn fleet_early_needs_a_list_from_this_poll() {
    let mut fixture = Fixture::new(KID, KID);
    fixture.bundled = Some(fixture.list(1, false, None));
    let mut module = Module::start(fixture, folder());
    let list = module.take(LIST);
    module.assert_slow("a bundled list").await;
    let mut module = module.restart(|_| {});
    assert_eq!(module.saved_seq(), 1);
    module.assert_slow("a saved list").await;
    assert_eq!(module.requested(), [LIST]);
    serve_list(&module.fixture.replies, &list);
    assert!(module.quick().await, "{}", module.issue());

    let mut module = new_computer();
    let keys = [model_key(KID, false, None), model_key(NEW, false, None)];
    let daemon = Daemon::new();
    daemon.offer(&module.fixture.sign_keys(2, &keys));
    module.poller.use_daemon_lists(daemon);
    module.assert_slow("the daemon's list").await;
    assert!(module.tick().await, "{}", module.issue());
}

/// Condition 5: the list is saved before anything is answered.
#[tokio::test]
async fn fleet_early_needs_the_list_on_disk() {
    let mut module = new_computer();
    let state = module.dir.path().join(STATE);
    let trust = |module: &Module, file| module.signals.catalog_trust.deny_write_for_tests(file);
    trust(&module, Some(state.clone()));
    module.assert_slow("the list is not saved").await;
    assert!(!state.exists());
    trust(&module, None);
    assert!(module.quick().await, "{}", module.issue());
    assert_eq!(module.saved_seq(), 1);
}

/// Condition 6: no cutoff names the snapshot or a later release, whoever signed it.
#[tokio::test]
async fn fleet_early_needs_a_snapshot_after_every_cutoff() {
    let mut module = new_computer();
    let mut closed = model_key(LATER_CUTOFF_KEY, true, Some(module.fixture.cutoff_two()));
    for state in ["retired", "compromised"] {
        closed["state"] = json!(state);
        let keys = [model_key(KID, false, None), closed.clone()];
        module.fixture.serve_keys(1, &keys);
        module = module.restart(|dir| {
            for file in [TRUST, STATE] {
                let _ = std::fs::remove_file(dir.join(file));
            }
        });
        module.assert_slow(state).await;
        assert_eq!(module.requested(), [LIST, "/v1/head"]);
    }
    // The next snapshot is past it.
    module.fixture.next(KID, Some("2026-11-21"));
    module.fixture.head(4, KID);
    assert!(module.quick().await, "{}", module.issue());
    module.assert_early(4).await;
    assert!(module.quick().await, "its own list does not end it");
    module.assert_early(4).await;
}

/// Condition 7: the history can't be loaded. The catalog goes on, with new releases.
#[tokio::test]
async fn fleet_early_catalog_goes_on_while_the_history_cannot_be_loaded() {
    const DAY: &str = "2026-11-21";
    let mut fixture = Fixture::new(KID, KID);
    let base = fixture.replies.lock().unwrap().remove(BASE_FILE).unwrap();
    // Everything after the snapshot is from the next day.
    fixture.snapshot.envelope.published_at_ms += 2 * 86_400_000;
    fixture.snapshot.envelope.upstream_observed_at_ms += 2 * 86_400_000;
    fixture.next(KID, None);
    fixture.head(2, KID);
    fixture.list(1, false, None);
    let mut module = Module::start(fixture, folder());
    assert!(module.quick().await, "{}", module.issue());
    assert!(!module.tick().await);
    module.assert_early(3).await;
    let trust = module.public();
    let (status, detail) = module.health();
    assert_eq!(status, HealthStatus::Ok);
    assert!(detail.contains("base.json"), "{detail}");
    module.assert_only_history_is_missing("the first failure");
    // The next try is not due yet.
    assert!(!module.tick().await);
    module.assert_only_history_is_missing("a poll without a try");

    module.fixture.next(KID, None);
    module.fixture.head(2, KID);
    assert!(module.quick().await, "{}", module.issue());
    module.assert_only_history_is_missing("a newer catalog arrived");
    assert!(!module.tick().await);
    module.assert_early(4).await;
    module.assert_only_history_is_missing("the next failure");

    // The day gets its own snapshot, and its releases are only in its file then.
    module.fixture.next(KID, None);
    let release = |number: u64| -> Value {
        serde_json::from_slice(&module.take(&format!("/v1/releases/{number}"))).unwrap()
    };
    let day = json!({"day": DAY, "releases": [release(3), release(4), release(5)]});
    let day = serde_json::to_vec(&day).unwrap();
    let path = format!("/v1/history/days/{DAY}.json");
    module.fixture.put_snapshot(&path, day, KID, false);
    module.fixture.next(KID, None);
    module.fixture.head(5, KID);
    assert!(module.quick().await, "{}", module.issue());
    module.assert_early(6).await;

    // An old copy of the store changes nothing.
    let head = module.take("/v1/head");
    module.fixture.back_to(5);
    module.fixture.head(5, KID);
    assert!(!module.quick().await);
    assert!(!module.tick().await);
    assert!(module.issue().contains("moved backwards"));
    module.assert_early(6).await;
    module.fixture.object("/v1/head", head);
    assert_eq!(module.events(), [Verified]);

    module.fixture.object(BASE_FILE, base.body);
    module.machine.pass(60);
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(6).await;
    assert!(module.is_complete());
    assert_eq!(module.public(), trust);
}

/// Condition 7: the signed history has another state at the snapshot that is served.
#[tokio::test]
async fn fleet_early_catalog_is_withdrawn_if_its_snapshot_has_another_history() {
    let mut fixture = Fixture::new(KID, KID);
    let before = fixture.snapshot.clone();
    let served = version(&before, "Served", KID);
    let other = version(&before, "Other", KID);
    served.attest(&mut fixture);
    let honest = fixture.replies.lock().unwrap()["/v1/history/days/2026-11-21.json"]
        .body
        .clone();
    let day = json!({"day": "2026-11-21", "releases": [other.release()]});
    let day = serde_json::to_vec(&day).unwrap();
    fixture.put_snapshot("/v1/history/days/2026-11-21.json", day, KID, true);
    fixture.head(3, KID);
    fixture.list(1, false, None);
    let mut module = Module::start(fixture, folder());
    assert!(module.quick().await, "{}", module.issue());
    let early = module.public();

    assert!(!module.tick().await);
    let why = "release 3 was served before its history was here, and the published history leads to another state there";
    let withdrawn = module.assert_withdrawn_because(why).await;
    assert_ne!(withdrawn.id, early.id);
    assert_eq!(module.events(), [Verified, Withdrawn]);
    assert_eq!(module.vault.bytes(), None);
    // It stays like this, also after a restart, and the quick way is closed.
    module.machine.pass(60);
    assert!(!module.quick().await);
    assert!(!module.tick().await);
    let mut module = module.restart(|_| {});
    assert!(!module.quick().await);
    assert_eq!(module.public().id, withdrawn.id);

    // A full proof ends it.
    let path = "/v1/history/days/2026-11-21.json";
    module.fixture.put_snapshot(path, honest, KID, true);
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(3).await;
    assert!(![early.id, withdrawn.id].contains(&module.public().id));
}

/// Condition 7: a later release that is served has another document.
#[tokio::test]
async fn fleet_early_catalog_is_withdrawn_if_a_later_release_has_another_document() {
    // The head can still be at that release, or past it.
    for head_goes_on in [false, true] {
        let mut fixture = Fixture::new(KID, KID);
        let before = fixture.snapshot.clone();
        let served = version(&before, "Served", KID);
        let other = version(&before, "Other", KID);
        served.publish(&mut fixture);
        fixture.list(1, false, None);
        let mut module = Module::start(fixture, folder());
        assert!(module.quick().await, "{}", module.issue());
        let early = module.public();

        other.publish(&mut module.fixture);
        if head_goes_on {
            module.fixture.next(KID, None);
            module.fixture.head(2, KID);
        }
        // The fourth release alone shows nothing. Its state is the same after both.
        assert_eq!(module.quick().await, head_goes_on);
        assert!(!module.tick().await);
        let why = "release 3 was served before its history was here";
        module.assert_withdrawn_because(why).await;
        module.assert_withdrawn_because("another document").await;
        assert_eq!(module.events(), [Verified, Withdrawn]);
        assert!(!module.is_complete());

        // Only a signed history says which of the two was approved.
        other.approve(&mut module.fixture);
        module.machine.pass(60);
        assert!(module.tick().await, "{}", module.issue());
        module.assert_served(4).await;
        assert_ne!(module.public().id, early.id);
        assert_eq!(module.names()[1..], ["\"Other\"", "\"Mini 4\""]);
        assert!(module.fault().unwrap().contains(why));
        assert_eq!(module.vault.record()["refuted"][0]["release"], 3);
    }
}

/// Condition 7: an earlier release in the signed history has a wrong signature, signer,
/// parent or hash. If this build only can't read it, that says nothing.
#[tokio::test]
async fn fleet_early_catalog_tells_a_wrong_history_from_an_unreadable_one() {
    let sign = |release: &mut Value| {
        let envelope = serde_json::from_value(release["envelope"].clone()).unwrap();
        let signatures = sign_envelope(&envelope, KID, &signer(KID)).unwrap();
        release["signatures"] = serde_json::to_value(signatures).unwrap();
    };
    let hash = json!(sha256(b"another state"));
    type Edit<'a> = Box<dyn Fn(&mut Value) + 'a>;
    let cases: [(&str, bool, Edit); 9] = [
        (
            "signature",
            true,
            Box::new(|r| r["envelope"]["curation_version"] = json!(9)),
        ),
        (
            "signer",
            true,
            Box::new(|r| r["signatures"]["kid"] = json!("nobody")),
        ),
        (
            "parent",
            true,
            Box::new(|r| {
                r["envelope"]["release"] = json!(4);
                r["envelope"]["parent"] = json!(3);
                sign(r);
            }),
        ),
        (
            "state",
            true,
            Box::new(|r| {
                r["envelope"]["state_hash"] = hash.clone();
                sign(r);
            }),
        ),
        (
            "change",
            true,
            Box::new(|r| r["change"]["upstream"][0]["value"] = json!("X")),
        ),
        (
            "envelope member",
            false,
            Box::new(|r| {
                // Its signature is about more than this build sees.
                let known = r["envelope"].clone();
                r["envelope"]["curation_version"] = json!(9);
                sign(r);
                r["envelope"] = known;
                r["envelope"]["new"] = json!(1);
            }),
        ),
        (
            "change member",
            false,
            Box::new(|r| {
                r["change"]["upstream"][0]["new"] = json!(1);
                r["envelope"]["change_hash"] = hash.clone();
                sign(r);
            }),
        ),
        (
            "operation",
            false,
            Box::new(|r| r["change"]["upstream"][0]["op"] = json!("new")),
        ),
        (
            "format",
            false,
            Box::new(|r| r["envelope"]["format"] = json!("ck-models-release/v2")),
        ),
    ];
    for (what, is_wrong, edit) in cases {
        let mut fixture = Fixture::new(KID, KID);
        let honest = fixture.replies.lock().unwrap()[DAY_TWO].body.clone();
        fixture.next(KID, Some("2026-11-21"));
        let mut day: Value = serde_json::from_slice(&honest).unwrap();
        edit(&mut day["releases"][0]);
        // The snapshot at release 3 names the changed file of the day before.
        let day = serde_json::to_vec(&day).unwrap();
        let history = fixture.snapshot.history_attestation.clone().unwrap();
        let mut body = history.body;
        body.history[1].sha256 = sha256(&day);
        fixture.object(DAY_TWO, day);
        fixture.attest(body, KID);
        fixture.head(3, KID);
        fixture.list(1, false, None);
        let mut module = Module::start(fixture, folder());
        assert!(module.quick().await, "{what}: {}", module.issue());
        assert!(!module.tick().await, "{what}");
        if is_wrong {
            let why = "the published history is wrong at release";
            module.assert_withdrawn_because(why).await;
        } else {
            module.assert_early(3).await;
        }
    }
}

/// A history that covers the release decides in the same installation.
#[tokio::test]
async fn fleet_early_catalog_gives_way_to_a_signed_history_at_once() {
    let mut fixture = Fixture::new(KID, KID);
    let before = fixture.snapshot.clone();
    let served = version(&before, "Served", KID);
    let other = version(&before, "Other", KID);
    served.publish(&mut fixture);
    fixture.list(1, false, None);
    let mut module = Module::start(fixture, folder());
    assert!(module.quick().await, "{}", module.issue());
    let early = module.public();
    other.approve(&mut module.fixture);
    assert!(module.tick().await, "{}", module.issue());
    assert_eq!(module.events(), [Verified, Withdrawn, Verified]);
    module.assert_served(4).await;
    assert_ne!(module.public().id, early.id);
}

/// A newer list between the first answer and the full proof.
#[tokio::test]
async fn fleet_early_catalog_ends_when_a_newer_list_closes_a_signer() {
    // Without a cutoff, no history is approved.
    let (mut module, early) = early().await;
    module.fixture.list(2, true, None);
    assert!(!module.quick().await);
    assert!(!module.tick().await);
    let withdrawn = module.assert(Withdrawn, false, Reads::Withdrawn).await;
    assert!(withdrawn.reason.contains(CLOSED), "{}", withdrawn.reason);
    assert_eq!(module.events(), [Withdrawn]);
    assert_eq!(module.health().0, HealthStatus::Degraded);
    // It was judged before the head was asked for.
    assert_eq!(module.requested()[..2], [LIST, "/v1/head"]);
    assert_ne!(withdrawn.id, early.id);

    // The next key goes on from the snapshot. Release 3 is dropped.
    let (mut module, early) = self::early().await;
    let mut compromised = model_key(KID, true, Some(module.fixture.cutoff_two()));
    compromised["state"] = json!("compromised");
    let keys = [compromised, model_key(NEW, false, None)];
    module.fixture.serve_keys(2, &keys);
    module.fixture.back_to(2);
    module.fixture.head(2, NEW);
    let base = module.take(BASE_FILE);
    assert!(!module.quick().await);
    assert!(!module.tick().await);
    module.assert_withdrawn_because("past the cutoff").await;
    module.fixture.object(BASE_FILE, base);
    module.machine.pass(60);
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(2).await;
    assert_ne!(module.public().id, early.id);
    assert_eq!(module.events(), [Withdrawn, Verified]);
}

/// A planned change of the key. The history proves what was served, so nobody has to
/// throw anything away.
#[tokio::test]
async fn fleet_early_catalog_waits_for_the_proof_of_a_retired_signer() {
    let fixture = Fixture::new(KID, KID);
    fixture.list(1, false, None);
    let base = fixture.replies.lock().unwrap().remove(BASE_FILE).unwrap();
    let mut module = Module::start(fixture, folder());
    assert!(module.quick().await, "{}", module.issue());
    let early = module.public();
    module
        .fixture
        .list(2, true, Some(module.fixture.cutoff_two()));
    module.fixture.head(2, NEW);
    assert!(!module.quick().await);
    assert!(!module.tick().await);
    module.assert_unavailable("is not active any more").await;
    assert_eq!(module.public(), early);
    assert_eq!(module.saved_seq(), 2);

    module.fixture.object(BASE_FILE, base.body);
    module.machine.pass(60);
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(2).await;
    let proven = module.public();
    assert_eq!((&proven.id, proven.key_list_seq), (&early.id, 2));
}

/// Only the head or the list of history files was signed by the key that falls, or the
/// newer list names a cutoff after the snapshot for a key that signed none of it.
#[tokio::test]
async fn fleet_early_catalog_ends_for_every_signature_and_for_a_later_cutoff() {
    for by in ["head", "attestation", "nothing"] {
        let fixture = Fixture::new(KID, if by == "attestation" { NEW } else { KID });
        fixture.head(2, if by == "head" { NEW } else { KID });
        fixture.list(1, false, None);
        fixture.replies.lock().unwrap().remove(BASE_FILE);
        let mut module = Module::start(fixture, folder());
        assert!(module.quick().await, "{}", module.issue());
        let mut fallen = model_key(NEW, true, Some(module.fixture.cutoff_two()));
        fallen["state"] = json!("compromised");
        let keys = [model_key(KID, false, None), fallen];
        module.fixture.serve_keys(2, &keys);
        module.fixture.head(2, KID);
        assert!(!module.tick().await);
        module
            .assert_withdrawn_because("the history has to prove")
            .await;
    }
}

/// A stop before the full proof: again a new computer, with another id, but never with
/// an older list.
#[tokio::test]
async fn fleet_early_catalog_starts_again_after_a_stop() {
    let (mut module, early) = early().await;
    let old = module.fixture.sign_keys(
        1,
        &[model_key(KID, false, None), model_key(NEW, false, None)],
    );
    let new = module.fixture.list(2, false, None);
    assert!(module.quick().await, "{}", module.issue());
    let mut module = module.restart(|_| {});
    module.assert_reads_wait("nothing is proven").await;
    assert_eq!(module.saved_seq(), 2);

    serve_list(&module.fixture.replies, &old);
    assert!(!module.quick().await);
    assert!(!module.tick().await);
    module.assert_reads(Reads::Unavailable).await;
    assert_eq!(module.saved_seq(), 2);

    serve_list(&module.fixture.replies, &new);
    assert!(module.quick().await, "{}", module.issue());
    module.assert_early(3).await;
    let again = module.public();
    assert_ne!(again.id, early.id);
    assert_eq!(module.events(), [Verified]);
    module.machine.pass(60);
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(3).await;
    assert_eq!(module.public(), again);
}

/// Stop at every write of the quick start and of the full proof.
#[tokio::test]
async fn fleet_early_catalog_survives_a_stop_at_each_write() {
    let run = |plan: Option<(usize, Fault)>| async move {
        let mut module = new_computer();
        let watch = Watch::new(module.dir.path(), plan);
        module.vault.watch(module.dir.path());
        let mut served = None;
        for step in 0..2 {
            let _ = match step {
                0 => module.quick().await,
                _ => module.tick().await,
            };
            if let HandlerOutcome::Response(bytes) = module.read().await {
                let reply: Value = serde_json::from_slice(&bytes).unwrap();
                served = Some(reply["trust_id"].as_str().unwrap().to_owned());
                assert_eq!(module.saved_seq(), 1, "an answer before the list was saved");
            }
        }
        let seen = watch.seen();
        (module, served, seen)
    };
    let (_, served, writes) = run(None).await;
    assert!(served.is_some());
    for what in ["current", "after current", "commit", "put", "after commit"] {
        let found = writes.iter().filter(|w| w.starts_with(what)).count();
        assert!(found > 0, "{what}: {writes:?}");
    }
    for (number, at) in writes.iter().enumerate() {
        let (module, served, _) = run(Some((number, Fault::Stop))).await;
        let mut module = module.restart(|_| {});
        module.assert_reads_wait(at).await;
        let proven = module.vault.bytes().is_some();
        let quick = module.quick().await;
        assert!(!(proven && quick), "{at}: quick with a record");
        assert!(module.tick().await, "{at}: {}", module.issue());
        module.assert_served(3).await;
        assert!(module.is_complete(), "{at}");
        let id = module.public().id;
        assert_eq!(module.vault.record()["trust_id"], id, "{at}");
        if let Some(served) = served.filter(|_| !proven) {
            assert_ne!(id, served, "{at}");
        }
        assert!(!module.dir.path().join("store.before-rebuild.db").exists());
        module.assert_like_a_fresh_one(at).await;
    }
}

/// What the poller does meanwhile can look healthy. The catalog is not.
#[tokio::test]
async fn fleet_health_is_degraded_while_the_catalog_is_withdrawn() {
    let mut module = Module::new(Fixture::new(KID, KID)).await;
    module.fixture.list(2, true, None);
    assert!(!module.tick().await);
    let trust = module.assert(Withdrawn, false, Reads::Withdrawn).await;
    module.signals.store_poll_result(None);
    module.signals.set_catalog_fault(None);
    module.signals.store_head_checked(crate::route::now_ms());
    let (status, detail) = module.health();
    assert_eq!(status, HealthStatus::Degraded, "{detail}");
    assert!(detail.contains(&trust.reason), "{detail}");
}

/// Only a history that can't be downloaded is no problem.
#[tokio::test]
async fn fleet_health_of_an_early_catalog_is_degraded_by_everything_else() {
    let (mut module, _) = early().await;
    module.assert_only_history_is_missing("the first failure");
    module.machine.set_free(0);
    assert!(!module.tick().await);
    assert_eq!(module.health().0, HealthStatus::Degraded);
    assert_eq!(module.cause().as_deref(), Some("disk_full"));
    module.machine.set_free(u64::MAX);

    // Nothing answers, so nobody knows either whether the catalog is still the current one.
    let replies = module.go_offline();
    assert!(!module.quick().await);
    assert!(!module.tick().await);
    assert_eq!(module.health().0, HealthStatus::Degraded);
    let cause = module.cause();
    assert_eq!(cause.as_deref(), Some("server_answer_unusable"));

    module.go_online(replies);
    module.machine.pass(60);
    assert!(module.quick().await, "{}", module.issue());
    assert!(module.tick().await, "{}", module.issue());
    assert!(module.is_complete());
    assert_eq!(
        (module.health().0, module.cause()),
        (HealthStatus::Ok, None)
    );
}

/// The current catalog alone says nothing about the size of the history.
#[tokio::test]
async fn fleet_early_catalog_asks_for_the_room_of_a_first_installation() {
    let (mut module, _) = early().await;
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(module.dir.path().join(STORE))
        .unwrap();
    let size = file.metadata().unwrap().len();
    file.set_len(20_000_000).unwrap();
    module.machine.pass(60);
    module.machine.set_free(899_999_999);
    assert!(!module.tick().await);
    assert!(
        module.issue().contains("needs 900000000 bytes"),
        "{}",
        module.issue()
    );
    file.set_len(size).unwrap();
}
