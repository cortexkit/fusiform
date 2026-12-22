//! Files that went back to an older state, or got lost. The records outside the
//! catalog folder say what this computer had, and no check ends below that.

use std::path::{Path, PathBuf};

use super::{
    super::{
        daemon::Daemon,
        trust::{drain_events, on_disk, recorded_releases, saved_list, signer_record, RECORD},
        two_versions::{names, version, CONFLICT},
    },
    rebuild::TestMachine,
    *,
};
use CatalogTrustState::{Verified, Withdrawn};

const TRUST_FILES: [&str; 2] = ["catalog-trust.json", RECORD];
const THIEF: [&str; 2] = ["\"Mini 3\"", "\"Mini 4\""];

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let to = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &to);
        } else {
            std::fs::copy(entry.path(), to).unwrap();
        }
    }
}

/// The data folder as it is now, with the database as one file.
fn backup(module: &Module) -> tempfile::TempDir {
    let saved = tempfile::tempdir().unwrap();
    for entry in std::fs::read_dir(module.dir.path()).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        // The running module holds these open, and Windows refuses to read them.
        if name.starts_with("store.db") || name.ends_with(".lease") {
            continue;
        }
        let to = saved.path().join(&name);
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &to);
        } else {
            std::fs::copy(entry.path(), to).unwrap();
        }
    }
    let db = rusqlite::Connection::open(module.store.path()).unwrap();
    let to = saved.path().join("store.db");
    db.execute_batch(&format!("VACUUM INTO '{}'", to.to_str().unwrap()))
        .unwrap();
    saved
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Restored {
    Database,
    /// Everything beside the trust files, which are kept in another folder.
    Folder,
    /// Also the trust files. Only the vault still knows better.
    Everything,
}

impl Module {
    fn restore(self, saved: &tempfile::TempDir, what: Restored) -> Self {
        self.fixture.requests.lock().unwrap().clear();
        let saved = saved.path().to_owned();
        self.restart_closed(|store| {
            let dir = store.parent().unwrap();
            let entries = |dir: &Path| -> Vec<PathBuf> {
                let entries = std::fs::read_dir(dir).unwrap();
                entries.map(|entry| entry.unwrap().path()).collect()
            };
            let restored = |path: &Path| {
                let name = path.file_name().unwrap().to_str().unwrap();
                match what {
                    Restored::Database => name.starts_with("store.db"),
                    Restored::Folder => !TRUST_FILES.contains(&name),
                    Restored::Everything => true,
                }
            };
            for path in entries(dir).iter().filter(|path| restored(path)) {
                if path.is_dir() {
                    std::fs::remove_dir_all(path).unwrap();
                } else {
                    std::fs::remove_file(path).unwrap();
                }
            }
            for path in entries(&saved).iter().filter(|path| restored(path)) {
                let to = dir.join(path.file_name().unwrap());
                if path.is_dir() {
                    copy(path, &to);
                } else {
                    std::fs::copy(path, to).unwrap();
                }
            }
        })
    }

    fn cursor(&self) -> u64 {
        let cursor = self.store.latest_store_release().unwrap();
        cursor.map_or(0, |cursor| cursor.release)
    }

    fn issue(&self) -> String {
        format!(
            "{:?}, refused: {:?}, fault: {:?}, trust: {:?}",
            self.signals.store_poll_issue(),
            self.signals.catalog_read_refusal(),
            self.signals.catalog_fault(),
            self.signals.catalog_trust.snapshot(),
        )
    }

    async fn assert_not_served(&self, at: &str) {
        let answer = request(&self.store, &self.signals, b"").await;
        assert!(!matches!(answer, HandlerOutcome::Response(_)), "{at}");
    }
}

/// A computer that took the thief's releases 3 and 4, then recovered to release 7
/// of the next key. Also returns the folder as it was before the recovery.
async fn recovered() -> (Module, tempfile::TempDir) {
    let mut module = Module::new().await;
    let before = module.fixture.snapshot.clone();
    for _ in 0..2 {
        module.fixture.next(KID, None);
    }
    module.fixture.head(2, KID);
    assert!(module.tick().await);
    let saved = backup(&module);
    let cutoff = module.fixture.cutoff_two();
    module.fixture.compromised_list(cutoff);
    module.fixture.snapshot = before;
    module.fixture.jump(NEW, 6);
    module.fixture.next(NEW, None);
    module.fixture.head(2, NEW);
    assert!(module.tick().await, "{}", module.issue());
    assert_eq!(module.cursor(), 7);
    assert_eq!(module.vault.record()["floor"]["release"], 7);
    (module, saved)
}

fn assert_recovered(module: &Module) {
    assert_eq!(module.cursor(), 7, "{}", module.issue());
    assert_eq!(on_disk(&module.store).state, Verified);
    assert!(!names(&module.store).iter().any(|name| name == THIEF[1]));
    assert_eq!(module.vault.record()["floor"]["release"], 7);
    assert_eq!(module.vault.record()["list_seq"], 2);
}

#[tokio::test]
async fn fleet_restored_files_never_bring_back_dropped_releases() {
    for what in [Restored::Folder, Restored::Everything] {
        let (module, saved) = recovered().await;
        let (record, online) = (
            module.vault.record(),
            module.fixture.replies.lock().unwrap().clone(),
        );
        module.go_offline();
        let mut module = module.restore(&saved, what);
        assert_eq!(module.cursor(), 4);
        for _ in 0..2 {
            assert!(!module.tick().await);
            module.assert_unavailable("this computer accepted 2").await;
            let fault = module.fault().expect("a fault that names the list");
            assert!(fault.contains("waiting for list 2"), "{fault}");
            assert_eq!(module.vault.record(), record, "{what:?}");
        }
        *module.fixture.replies.lock().unwrap() = online;
        assert!(module.tick().await, "{what:?}: {}", module.issue());
        module.assert_serves().await;
        assert_recovered(&module);
        // This computer had the right rows before, so something changed them.
        assert!(
            module.fault().unwrap().contains("rebuilt 1 time"),
            "{what:?}"
        );
    }
}

#[tokio::test]
async fn fleet_restored_database_is_repaired_without_a_network() {
    for vault_answers in [true, false] {
        let (module, saved) = recovered().await;
        let id = on_disk(&module.store).id;
        module.go_offline();
        if !vault_answers {
            module.vault.outage(Some(Outage::Refused));
        }
        let mut module = module.restore(&saved, Restored::Database);
        module.assert_not_served("before the first poll").await;
        assert!(!module.tick().await);
        module.assert_serves().await;
        assert_eq!(module.requested(), [LIST]);
        module.vault.outage(None);
        if vault_answers {
            assert_recovered(&module);
        }
        assert_eq!(module.cursor(), 7);
        assert_ne!(on_disk(&module.store).id, id);
        assert!(module.fault().unwrap().contains("rebuilt 1 time"));
    }
}

#[tokio::test]
async fn fleet_restored_catalog_does_not_end_below_the_last_verified_release() {
    // An old compromise in the list says nothing about the releases after it,
    // also when nobody here can name their signers any more.
    for lose_signers in [false, true] {
        let (module, _saved) = recovered().await;
        let head = {
            let mut shorter = module.fixture.snapshot.clone();
            let replies = module.fixture.replies.lock().unwrap();
            let sixth: Release = serde_json::from_slice(&replies["/v1/releases/6"].body).unwrap();
            shorter.envelope = sixth.envelope;
            shorter
        };
        let full = module.fixture.snapshot.clone();
        let mut module = module.restart(|store| {
            forget_local_files(store);
            if lose_signers {
                std::fs::remove_file(signer_record(store)).unwrap();
            }
            change_price(store);
        });
        module.fixture.snapshot = head;
        module.fixture.head(2, NEW);
        let seventh = module
            .fixture
            .replies
            .lock()
            .unwrap()
            .remove("/v1/releases/7");
        assert!(!module.tick().await);
        assert!(
            module.issue().contains("moved backwards"),
            "{}",
            module.issue()
        );
        module
            .assert_not_served("below the last verified release")
            .await;
        assert_eq!(module.cursor(), 7);

        let seventh = seventh.unwrap();
        module.fixture.object("/v1/releases/7", seventh.body);
        module.fixture.snapshot = full;
        module.fixture.head(2, NEW);
        assert!(module.tick().await, "{}", module.issue());
        module.assert_serves().await;
        assert_recovered(&module);
    }
}

#[tokio::test]
async fn fleet_lost_signer_record_is_learned_again_without_a_network() {
    let (module, _saved) = recovered().await;
    let id = on_disk(&module.store).id;
    module.go_offline();
    let mut module = module.restart(|store| {
        std::fs::remove_file(signer_record(store)).unwrap();
    });
    assert!(!module.tick().await);
    module.assert_serves().await;
    assert_recovered(&module);
    // Nobody knew who signed the releases, and one key is compromised.
    assert_eq!(drain_events(&module.signals), [Withdrawn, Verified]);
    assert_ne!(on_disk(&module.store).id, id);
    assert!(module.fault().is_none());
    assert_eq!(recorded_releases(&module.store).releases.len(), 4);
}

/// A stop between the local record and the commit leaves a record that names
/// other documents than the rows hold, even if the rows of both look the same.
#[tokio::test]
async fn fleet_vault_record_has_to_name_the_same_documents_as_the_local_one() {
    let mut module = Module::new().await;
    let before = module.fixture.snapshot.clone();
    version(&before, "Applied", KID).publish(&mut module.fixture);
    assert!(module.tick().await);
    let record = recorded_releases(&module.store);
    let mut other = record.releases[2].clone();
    other.envelope.published_at_ms += 1;
    other.signature = sign_envelope(&other.envelope, KID, &signer(KID)).unwrap();
    let mut releases = record.releases.as_ref().clone();
    releases[2] = other;
    let changed = record.with(Arc::new(releases), Vec::new(), None);
    module.go_offline();
    let mut module = module.restart(|store| {
        forget_local_files(store);
        let mut file = crate::store_poll::local_record::RecordFile::beside(store.path());
        file.save(changed).unwrap();
    });
    assert!(!module.tick().await);
    module.assert_unavailable("waiting for proof").await;
    // It is no fault of the rows either.
    assert!(module.fault().is_none());
}

/// The records outside the folder name the version that lost. Only a digest is
/// left of it, and the signed history still replaces it.
#[tokio::test]
async fn fleet_signed_history_replaces_a_version_of_which_only_the_digest_is_left() {
    let mut module = Module::new().await;
    let before = module.fixture.snapshot.clone();
    version(&before, "Applied", KID).publish(&mut module.fixture);
    assert!(module.tick().await);
    let id = on_disk(&module.store).id;
    let other = version(&before, "Other", KID);
    other.publish(&mut module.fixture);
    let mut module = module.restart(|store| {
        forget_local_files(store);
        std::fs::remove_file(signer_record(store)).unwrap();
    });
    let machine = TestMachine::install(&mut module, u64::MAX);
    // Without a history that covers it, nobody can tell.
    assert!(!module.tick().await);
    module.assert_unavailable("two signed versions").await;
    assert!(module
        .fault()
        .unwrap()
        .contains("waiting for a signed history"));

    other.approve(&mut module.fixture);
    machine.pass(10);
    assert!(module.tick().await, "{}", module.issue());
    module.assert_serves().await;
    assert_eq!(names(&module.store)[1..], ["\"Other\"", "\"Mini 4\""]);
    assert_eq!(drain_events(&module.signals), [Withdrawn, Verified]);
    assert_ne!(on_disk(&module.store).id, id);
    let fault = module.fault().expect("a reported fault");
    assert!(fault.contains("have two signed versions"), "{fault}");
    assert_eq!(module.vault.record()["floor"]["release"], 4);
}

#[tokio::test]
async fn fleet_two_signed_histories_stay_open_when_only_a_digest_is_left() {
    let mut fixture = Fixture::new(KID, KID).with_base_plan_price();
    let before = fixture.snapshot.clone();
    let applied = version(&before, "Applied", KID);
    applied.approve(&mut fixture);
    fixture.list(1, false, None);
    let mut module = Module::start(fixture, tempfile::tempdir().unwrap(), Arc::default());
    assert!(module.tick().await);
    assert_eq!(module.vault.record()["floor"]["covered"]["release"], 3);

    version(&before, "Other", KID).approve(&mut module.fixture);
    let mut module = module.restart(|store| {
        forget_local_files(store);
        std::fs::remove_file(signer_record(store)).unwrap();
    });
    assert!(!module.tick().await);
    module
        .assert_unavailable("two signed histories disagree")
        .await;

    // A key list with a cutoff ends it, at once.
    applied.approve(&mut module.fixture);
    let cutoff = applied.cutoff(&module.fixture);
    module.fixture.list(2, true, Some(cutoff));
    assert!(module.tick().await, "{}", module.issue());
    module.assert_serves().await;
    assert_eq!(names(&module.store)[1..], ["\"Applied\"", "\"Mini 4\""]);
}

#[tokio::test]
async fn fleet_same_cutoffs_in_a_later_list_change_nothing() {
    let (mut module, _saved) = recovered().await;
    let trust = on_disk(&module.store);
    drain_events(&module.signals);
    let compromised = |fixture: &Fixture| {
        let mut key = model_key(KID, true, Some(fixture.cutoff_two()));
        key["state"] = json!("compromised");
        key
    };
    for (seq, restarted) in [(3, false), (4, true)] {
        let mut keys = vec![compromised(&module.fixture), model_key(NEW, false, None)];
        if restarted {
            // A new active key does not change what was proven either.
            keys.push(model_key(LATER_CUTOFF_KEY, false, None));
            module = module.restart(|_| ());
        }
        module.fixture.serve_keys(seq, &keys);
        module.fixture.requests.lock().unwrap().clear();
        assert!(module.tick().await, "{}", module.issue());
        assert_eq!(module.requested(), [LIST, "/v1/head"]);
        module.assert_serves().await;
        assert!(drain_events(&module.signals).is_empty());
        let now = on_disk(&module.store);
        assert_eq!((now.id, now.key_list_seq), (trust.id.clone(), seq));
    }
}

#[tokio::test]
async fn fleet_gap_needs_its_cutoff_in_the_current_list() {
    // The compromised key signed only the dropped releases.
    let mut fixture = Fixture::new(NEW, NEW);
    let mut genesis: Release = serde_json::from_slice(FIRST).unwrap();
    genesis.signatures = sign_envelope(&genesis.envelope, NEW, &signer(NEW)).unwrap();
    fixture.object("/v1/releases/1", serde_json::to_vec(&genesis).unwrap());
    let list = |fixture: &Fixture, seq: u64, cutoff: Option<Value>| {
        let mut thief = model_key(KID, true, cutoff);
        thief["state"] = json!("compromised");
        fixture.serve_keys(seq, &[thief, model_key(NEW, false, None)]);
    };
    list(&fixture, 1, Some(fixture.cutoff_two()));
    fixture.jump(NEW, 6);
    fixture.head(2, NEW);
    let mut module = Module::start(fixture, tempfile::tempdir().unwrap(), Arc::default());
    assert!(module.tick().await, "{}", module.issue());
    assert_eq!(module.cursor(), 6);

    // A cutoff can be removed. Every signature stays valid, the gap does not. What
    // is left are the releases before it.
    let id = on_disk(&module.store).id;
    list(&module.fixture, 2, None);
    assert!(!module.tick().await);
    let trust = on_disk(&module.store);
    assert_eq!(trust.state, Withdrawn);
    assert!(trust.reason.contains("across a gap"), "{trust:?}");
    module
        .assert_not_served("after a gap that nothing permits")
        .await;
    for restarted in [false, true] {
        if restarted {
            module = module.restart(|_| ());
        }
        assert!(!module.tick().await, "the store still publishes release 6");
        assert_eq!(module.cursor(), 2, "{}", module.issue());
        module.assert_serves().await;
        let now = on_disk(&module.store);
        assert_eq!(now.state, Verified);
        assert_ne!(now.id, id);
    }
}

#[tokio::test]
async fn fleet_head_with_another_version_of_the_applied_release_opens_the_conflict() {
    for same_state in [false, true] {
        let mut module = Module::new().await;
        let before = module.fixture.snapshot.clone();
        version(&before, "Applied", KID).publish(&mut module.fixture);
        assert!(module.tick().await);
        if same_state {
            // Only the publication time differs.
            let mut later = before.clone();
            later.envelope.published_at_ms += 1;
            version(&later, "Applied", KID).publish(&mut module.fixture);
        } else {
            version(&before, "Other", KID).publish(&mut module.fixture);
        }
        assert!(!module.tick().await);
        module.assert_unavailable(CONFLICT).await;
        assert!(module.fault().unwrap().contains(CONFLICT));
        assert!(recorded_releases(&module.store).conflict.is_some());

        // Also for the next start, whose vault record still matches the rows.
        module.go_offline();
        let mut module = module.restart(|_| ());
        assert!(!module.tick().await);
        module.assert_unavailable(CONFLICT).await;
    }
}

/// Once the list refuses the other version, there are no two versions any more.
#[tokio::test]
async fn fleet_refused_version_ends_the_conflict_even_of_the_first_release() {
    for restarted in [false, true] {
        let module = Module::new().await;
        let mut module = module.restart(|store| {
            forget_local_files(store);
            std::fs::remove_file(store.path().with_file_name("catalog-store-id")).unwrap();
        });
        let first = module.fixture.replies.lock().unwrap()["/v1/releases/1"].clone();
        let mut other: Release = serde_json::from_slice(FIRST).unwrap();
        other.envelope.published_at_ms -= 1;
        other.signatures = sign_envelope(&other.envelope, NEW, &signer(NEW)).unwrap();
        let other = serde_json::to_vec(&other).unwrap();
        module.fixture.object("/v1/releases/1", other);
        assert!(!module.tick().await);
        module
            .assert_unavailable("release 1 has two signed versions")
            .await;

        module.fixture.object("/v1/releases/1", first.body);
        let keys = [model_key(KID, false, None), model_key(NEW, true, None)];
        module.fixture.serve_keys(2, &keys);
        if restarted {
            module = module.restart(|_| ());
        }
        assert!(module.tick().await, "{}", module.issue());
        module.assert_serves().await;
        assert!(module.fault().is_none());
    }
}

#[tokio::test]
async fn fleet_list_after_two_with_one_sequence_has_to_follow_both() {
    for daemon_first in [false, true] {
        let mut module = Module::new().await;
        let daemon = Daemon::new();
        module.poller.use_daemon_lists(daemon.clone());
        let keys = |closed: bool| {
            [
                model_key(KID, false, None),
                model_key(NEW, false, None),
                model_key(LATER_CUTOFF_KEY, closed, None),
            ]
        };
        let (kept, other) = (
            module.fixture.sign_keys(2, &keys(false)),
            module.fixture.sign_keys(2, &keys(true)),
        );
        if daemon_first {
            daemon.offer(&kept);
            serve_list(&module.fixture.replies, &other);
        } else {
            serve_list(&module.fixture.replies, &kept);
            assert!(module.tick().await);
            daemon.offer(&other);
        }
        assert!(!module.tick().await);
        module.assert_serves().await;

        // Both sources agree again, and this computer still knows of the other
        // list. The third one follows only one of the two.
        let mut module = module.restart(|_| ());
        serve_list(&module.fixture.replies, &kept);
        assert!(!module.tick().await);
        assert!(module.issue().contains("conflicting"), "{}", module.issue());
        module.fixture.serve_keys(3, &keys(false));
        assert!(!module.tick().await);
        assert!(
            module.issue().contains("one of the two lists"),
            "{}",
            module.issue()
        );
        assert_eq!(on_disk(&module.store).key_list_seq, 2);

        module.fixture.serve_keys(3, &keys(true));
        assert!(module.tick().await, "{}", module.issue());
        assert_eq!(on_disk(&module.store).key_list_seq, 3);
        module.assert_serves().await;
    }
}

#[tokio::test]
async fn fleet_damaged_list_is_repaired_by_a_fetched_one_at_the_floor() {
    let mut module = Module::new().await;
    let older = module.fixture.list(1, false, None);
    let newer = module.fixture.list(2, false, None);
    assert!(module.tick().await);
    module.fixture.bundled = Some(older.clone());
    module.fixture.replies.lock().unwrap().remove(LIST);
    let mut module = module.restart(|store| std::fs::write(saved_list(store), b"{").unwrap());
    // The bundled list is older than the damaged one may be.
    assert!(!module.tick().await);
    module.assert_not_served("without a list").await;
    serve_list(&module.fixture.replies, &older);
    assert!(!module.tick().await);
    module.assert_unavailable("this computer accepted 2").await;

    serve_list(&module.fixture.replies, &newer);
    assert!(module.tick().await, "{}", module.issue());
    module.assert_serves().await;
    assert_eq!(super::super::trust::saved_seq(&module.store), 2);
}

/// A withdrawal that could not write the trust file removed it, and stopped before
/// it saved the key list.
#[tokio::test]
async fn fleet_missing_trust_file_waits_for_a_fetched_list() {
    for withdrawn in [false, true] {
        let module = Module::new().await;
        let list = module.take_list();
        let mut module = module.restart(|store| {
            std::fs::remove_file(trust::file(store)).unwrap();
        });
        for _ in 0..2 {
            for body in [&b""[..], br#"{"name":"catalog.status"}"#] {
                let reason = "waiting for a signing key list";
                assert_refused(&module.store, &module.signals, body, reason).await;
            }
            assert!(!module.tick().await);
            assert!(!trust::file(&module.store).exists());
        }
        if withdrawn {
            module.fixture.list(2, true, None);
            assert!(!module.tick().await);
            assert_eq!(on_disk(&module.store).state, Withdrawn);
            assert_withdrawn(&module.store, &module.signals, b"", WITHDRAWN).await;
        } else {
            serve_list(&module.fixture.replies, &list);
            assert!(module.tick().await, "{}", module.issue());
            assert_eq!(on_disk(&module.store).state, Verified);
            module.assert_serves().await;
        }
    }
}

impl Module {
    fn take_list(&self) -> Vec<u8> {
        let mut replies = self.fixture.replies.lock().unwrap();
        replies.remove(LIST).unwrap().body
    }
}

#[tokio::test]
async fn fleet_failed_local_check_is_repeated_without_a_restart_or_a_network() {
    let module = Module::new().await;
    module.vault.outage(Some(Outage::Refused));
    module.go_offline();
    let folder = |store: &CatalogStore| store.path().with_file_name("signed-archive");
    let mut module = module.restart(|store| {
        let away = store.path().with_file_name("away");
        std::fs::rename(folder(store), away).unwrap();
    });
    let machine = TestMachine::install(&mut module, u64::MAX);
    assert!(!module.tick().await);
    module.assert_unavailable("waiting for proof").await;
    let away = module.store.path().with_file_name("away");
    std::fs::rename(away, folder(&module.store)).unwrap();
    assert!(!module.tick().await);
    module.assert_unavailable("waiting for proof").await;
    machine.pass(10);
    assert!(!module.tick().await, "the poll itself has no network");
    module.assert_serves().await;
}

/// Too little room for the comparison says nothing about the signed files.
#[tokio::test]
async fn fleet_full_disk_during_a_check_keeps_the_local_files_and_waits() {
    use crate::files::faults::{Fault, Watch};

    let module = Module::new().await;
    module.vault.outage(Some(Outage::Refused));
    let mut module = module.restart(|_| ());
    let machine = TestMachine::install(&mut module, u64::MAX);
    let watch = Watch::new(module.dir.path(), Some((0, Fault::Once)));
    for _ in 0..3 {
        assert!(!module.tick().await, "{:?}", watch.seen());
        module
            .assert_unavailable("could not check the stored catalog")
            .await;
        let fault = module.fault().unwrap();
        assert!(fault.contains("the next try is at 20"), "{fault}");
    }
    assert_eq!(watch.seen(), ["scratch store.db"]);
    machine.pass(10);
    assert!(module.tick().await, "{}", module.issue());
    module.assert_serves().await;
    // Everything came from this computer.
    let downloaded = module.requested();
    assert!(
        downloaded
            .iter()
            .all(|path| path == LIST || path == "/v1/head"),
        "{downloaded:?}"
    );
}
