//! Stop the module at each of its writes, or make one of them fail, and look at
//! what it says afterwards: offline, then with the correct files published.
//!
//! Two things hold at every point. Nothing that this computer has learned to be
//! unapproved is answered or reported verified, and in the end every computer
//! has the catalog of a fresh one.

use super::{
    super::{
        trust::{on_disk, recorded_releases, saved_seq},
        two_versions::{names, version, Version},
    },
    rebuild::TestMachine,
    *,
};
use crate::files::faults::{Fault, Watch};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Sequence {
    /// The first installation.
    Install,
    /// New releases, and then a newer snapshot for the local files.
    Update,
    /// The key of the applied releases is compromised. They are withdrawn, dropped
    /// and followed by a release with a higher number.
    Recover,
    /// The proof of the first cutoff is missing. Meanwhile a second key falls.
    SecondWithdrawal,
    /// The key of the applied releases is closed without a cutoff.
    Close,
    /// The stored rows were changed while the module was stopped.
    Rebuild,
    /// The applied release has a second version, and the history names that one.
    Conflict,
}
use Sequence::*;

/// Publish what follows release 2 after the thief's releases were dropped.
fn publish_approved(fixture: &mut Fixture, before: &Snapshot, signed_by: &str) {
    fixture.snapshot = before.clone();
    let key = signer(signed_by);
    let mut release = next_release_with_name(&mut fixture.snapshot, &key, "Approved");
    release.envelope.release = 6;
    release.signatures = sign_envelope(&release.envelope, signed_by, &key).unwrap();
    fixture.snapshot.envelope = release.envelope.clone();
    fixture.snapshot.signatures = release.signatures.clone();
    let bytes = serde_json::to_vec(&release).unwrap();
    fixture.object("/v1/releases/6", bytes);
    fixture.head(2, signed_by);
}

struct Case {
    sequence: Sequence,
    /// The published state at release 2.
    before: Snapshot,
    other: Option<Version>,
}

impl Case {
    async fn new(sequence: Sequence) -> (Self, Module) {
        let mut module = if sequence == Install {
            let fixture = Fixture::new(KID, KID).with_base_plan_price();
            fixture.list(1, false, None);
            Module::start(fixture, tempfile::tempdir().unwrap(), Arc::default())
        } else {
            Module::new().await
        };
        let before = module.fixture.snapshot.clone();
        let mut other = None;
        match sequence {
            Recover | SecondWithdrawal | Close => {
                for _ in 0..2 {
                    module.fixture.next(KID, None);
                }
                module.fixture.head(2, KID);
                assert!(module.tick().await);
            }
            Conflict => {
                version(&before, "Applied", KID).publish(&mut module.fixture);
                assert!(module.tick().await);
                other = Some(version(&before, "Other", KID));
            }
            Rebuild => module = module.restart(change_price),
            Install | Update => (),
        }
        let case = Self {
            sequence,
            before,
            other,
        };
        (case, module)
    }

    /// The published files change, and the module polls. `step` counts from zero.
    fn publish(&self, module: &mut Module, step: usize) {
        let fixture = &mut module.fixture;
        let cutoff = || Some(fixture.cutoff_two());
        let compromised = |kid: &str, cutoff: Option<Value>| {
            let mut key = model_key(kid, true, cutoff);
            key["state"] = json!("compromised");
            key
        };
        match (self.sequence, step) {
            (Update, 0) => {
                fixture.next(KID, Some("2026-11-21"));
                fixture.next(KID, Some("2026-11-23"));
                fixture.head(2, KID);
            }
            (Update, 1) => {
                module.poller.archive_limit = 1;
                fixture.next(KID, Some("2026-11-25"));
                fixture.head(5, KID);
            }
            (Recover, 0) => {
                let keys = [compromised(KID, cutoff()), model_key(NEW, false, None)];
                fixture.serve_keys(2, &keys);
                publish_approved(fixture, &self.before, NEW);
            }
            (SecondWithdrawal, 0) => {
                let keys = [compromised(KID, cutoff()), model_key(NEW, false, None)];
                fixture.serve_keys(2, &keys);
                forget_local_files(&module.store);
                let gone = module.fixture.replies.lock().unwrap().remove(PROOF);
                assert!(gone.is_some());
            }
            (SecondWithdrawal, 1) => {
                self.publish_all(module);
            }
            (Close, 0) => {
                fixture.list(2, true, None);
            }
            (Conflict, 0) => self.other.as_ref().unwrap().publish(fixture),
            (Conflict, 1) => self.other.as_ref().unwrap().approve(fixture),
            _ => (),
        }
    }

    /// What the store publishes in the end.
    fn publish_all(&self, module: &mut Module) {
        if let Some(other) = &self.other {
            other.approve(&mut module.fixture);
        }
        if self.sequence != SecondWithdrawal {
            return;
        }
        let fixture = &mut module.fixture;
        // The snapshot is signed again with the same content.
        let fresh = Fixture::new(KID, KID).with_base_plan_price();
        let proof = fresh.replies.lock().unwrap()[PROOF].clone();
        fixture.object(PROOF, proof.body);
        let mut keys = [
            model_key(KID, true, Some(fixture.cutoff_two())),
            model_key(NEW, true, None),
            model_key(LATER_CUTOFF_KEY, false, None),
        ];
        for key in &mut keys[..2] {
            key["state"] = json!("compromised");
        }
        fixture.serve_keys(3, &keys);
        publish_approved(fixture, &self.before, LATER_CUTOFF_KEY);
    }

    fn unapproved(&self, store: &CatalogStore) -> bool {
        let names = names(store);
        let has = |name: &str| names.iter().any(|known| known == name);
        match self.sequence {
            Recover | SecondWithdrawal | Close => has("\"Mini 3\"") || has("\"Mini 4\""),
            Conflict => has("\"Applied\""),
            Rebuild => {
                let db = rusqlite::Connection::open(store.path()).unwrap();
                let sql = "SELECT minor_units FROM plan_price_era WHERE id = 1";
                db.query_row(sql, [], |row| row.get::<_, i64>(0)).unwrap() != 2000
            }
            Install | Update => false,
        }
    }

    /// Whether anything on this computer says that the applied releases are not
    /// approved. A computer that stopped before its first write knows nothing.
    fn learned(&self, module: &Module) -> bool {
        let file = trust::file(&module.store);
        match self.sequence {
            Recover | SecondWithdrawal | Close => {
                let public = file.exists().then(|| on_disk(&module.store).key_list_seq);
                public.is_none_or(|seq| seq > 1)
                    || saved_seq(&module.store) > 1
                    || module.vault.record()["list_seq"] != 1
            }
            Conflict => recorded_releases(&module.store).conflict.is_some(),
            Rebuild => true,
            Install | Update => false,
        }
    }

    /// The first of the two things that always hold.
    async fn check(&self, module: &Module, learned: bool, at: &str) {
        let body =
            br#"{"name":"catalog.get","arguments":{"provider_id":"zeta","model_id":"mini"}}"#;
        let answer = request(&module.store, &module.signals, body).await;
        let served = matches!(answer, HandlerOutcome::Response(_));
        // While two versions are open, the file stays as it is and only reads wait.
        // Changed rows are this computer's own problem in the same way.
        let file = trust::file(&module.store);
        let named = matches!(self.sequence, Recover | SecondWithdrawal | Close)
            && file.exists()
            && on_disk(&module.store).state == CatalogTrustState::Verified;
        assert!(
            !(learned && (served || named) && self.unapproved(&module.store)),
            "{at}: unapproved releases, served: {served}, named verified: {named}"
        );
    }

    /// The second one: a few polls with the correct files, and the catalog is that
    /// of a fresh computer.
    async fn finish(&self, module: &mut Module, machine: &TestMachine, at: &str) {
        self.publish_all(module);
        for _ in 0..6 {
            module.tick().await;
            self.check(module, self.learned(module), at).await;
            machine.pass(61);
        }
        let issue = module.signals.store_poll_issue();
        if self.sequence == Close {
            assert_eq!(
                on_disk(&module.store).state,
                CatalogTrustState::Withdrawn,
                "{at}"
            );
            return;
        }
        let trust = on_disk(&module.store);
        assert_eq!(trust.state, CatalogTrustState::Verified, "{at}: {issue:?}");
        assert!(issue.is_none(), "{at}: {issue:?}");
        module.assert_serves().await;
        assert!(!self.unapproved(&module.store), "{at}");
        if matches!(self.sequence, Install | Update) {
            assert_eq!(module.fault(), None, "{at}");
        }
        let fresh = tempfile::tempdir().unwrap();
        let store = module.fixture.store(&fresh);
        let (mut poller, signals) = module.fixture.start(&store);
        let vault = Arc::new(Vault::default());
        poller.use_vault_with_patience(vault.clone(), Duration::ZERO);
        assert!(
            poller.poll_tick(&store, &signals).await,
            "{at}: a fresh one"
        );
        let (here, there) = (module.vault.record(), vault.record());
        for field in ["fingerprint", "signed_rows", "list_seq"] {
            assert_eq!(here[field], there[field], "{at}: {field}");
        }
        for field in ["release", "documents"] {
            assert_eq!(here["floor"][field], there["floor"][field], "{at}: {field}");
        }
    }
}

const PROOF: &str = "/v1/snapshots/2";

/// Run the sequence with one failing write. Returns whether there was such a
/// write, and the writes that were made.
async fn run(sequence: Sequence, number: usize, fault: Fault) -> Option<String> {
    let (case, mut module) = Case::new(sequence).await;
    let mut machine = TestMachine::install(&mut module, u64::MAX);
    module.vault.watch(module.dir.path());
    let watch = Watch::new(module.dir.path(), Some((number, fault)));
    for step in 0..2 {
        case.publish(&mut module, step);
        module.tick().await;
        if fault == Fault::Once {
            // This process knows more than the disk does.
            let learned = !matches!(sequence, Conflict) || module.poller.conflict.is_some();
            let at = format!("{sequence:?}, write {number} failed");
            case.check(&module, learned, &at).await;
        } else if watch.seen().len() > number {
            break;
        }
        machine.pass(61);
    }
    let write = watch.seen().get(number).cloned()?;
    let at = format!("{sequence:?}, {fault:?} at write {number} ({write})");
    drop(watch);

    if fault == Fault::Stop {
        let online = module.fixture.replies.lock().unwrap().clone();
        module.go_offline();
        module = module.restart(|_| ());
        machine = TestMachine::install(&mut module, u64::MAX);
        let learned = case.learned(&module);
        case.check(&module, learned, &at).await;
        for _ in 0..2 {
            module.tick().await;
            case.check(&module, learned, &format!("{at}, offline"))
                .await;
            machine.pass(61);
        }
        *module.fixture.replies.lock().unwrap() = online;
    }
    case.finish(&mut module, &machine, &at).await;

    // What it wrote in the end is enough for the next start without a network.
    module.go_offline();
    let mut module = module.restart(|_| ());
    module.tick().await;
    let at = format!("{at}, after the end");
    case.check(&module, case.learned(&module), &at).await;
    if sequence != Close {
        module.assert_serves().await;
    }
    Some(write)
}

async fn every_write(sequence: Sequence, expected: &[&str]) {
    for fault in [Fault::Stop, Fault::Once] {
        let mut writes = Vec::new();
        while let Some(write) = run(sequence, writes.len(), fault).await {
            writes.push(write);
            assert!(writes.len() < 100, "{writes:?}");
        }
        for expected in expected {
            let made = writes.iter().any(|write| write.contains(expected));
            assert!(
                made,
                "{sequence:?} never made the write {expected:?}: {writes:?}"
            );
        }
    }
}

#[tokio::test]
async fn fleet_every_write_of_an_installation_can_fail() {
    every_write(Install, &["commit", "applied-catalog.jsonl", "vault"]).await;
}

#[tokio::test]
async fn fleet_every_write_of_an_update_can_fail() {
    every_write(
        Update,
        &["append applied-catalog.jsonl", "commit", "snapshots/5"],
    )
    .await;
}

#[tokio::test]
async fn fleet_every_write_of_a_recovery_can_fail() {
    let writes = [
        "replace catalog-trust.json",
        "signing-key-list.json",
        "catalog-trust-record.json",
        "swap",
        "after swap",
        "commit",
    ];
    every_write(Recover, &writes).await;
}

#[tokio::test]
async fn fleet_every_write_of_a_second_withdrawal_can_fail() {
    every_write(SecondWithdrawal, &["replace catalog-trust.json", "swap"]).await;
}

#[tokio::test]
async fn fleet_every_write_of_a_final_withdrawal_can_fail() {
    let writes = ["replace catalog-trust.json", "signing-key-list.json"];
    every_write(Close, &writes).await;
}

#[tokio::test]
async fn fleet_every_write_of_a_rebuild_can_fail() {
    every_write(Rebuild, &["catalog-rebuilds.json", "swap", "after swap"]).await;
}

#[tokio::test]
async fn fleet_every_write_of_a_conflict_can_fail() {
    every_write(Conflict, &["append applied-catalog.jsonl", "swap"]).await;
}

/// A stop between the local record and the swap: the record names the new chain,
/// the rows are the old ones, and the vault describes those. That is no match. It
/// ends in the comparison of the rows and in their replacement.
#[tokio::test]
async fn fleet_record_ahead_of_the_rows_is_compared_and_never_matched() {
    for sequence in [Recover, Conflict] {
        let writes = writes_of(sequence).await;
        let swap = writes.iter().position(|write| write.starts_with("swap"));
        let (case, mut module) = Case::new(sequence).await;
        TestMachine::install(&mut module, u64::MAX);
        module.vault.watch(module.dir.path());
        let watch = Watch::new(module.dir.path(), Some((swap.unwrap(), Fault::Stop)));
        for step in 0..2 {
            case.publish(&mut module, step);
            module.tick().await;
        }
        drop(watch);
        let old = module.vault.record();
        module.go_offline();
        let mut module = module.restart(|_| ());
        TestMachine::install(&mut module, u64::MAX);
        assert!(case.unapproved(&module.store), "the rows are the old ones");
        let record = recorded_releases(&module.store);
        let rows = module.store.store_releases().unwrap();
        let last = record.releases.last().unwrap();
        assert!(!last.matches(rows.last().unwrap()));

        assert!(!module.tick().await, "the poll itself has no network");
        module.assert_serves().await;
        assert!(!case.unapproved(&module.store), "{sequence:?}");
        assert_eq!(on_disk(&module.store).state, CatalogTrustState::Verified);
        assert_ne!(module.vault.record(), old);
        let kept = module
            .store
            .path()
            .with_file_name(fusiform_store::REPLACED_STORE_FILE);
        assert!(kept.exists(), "the rows were replaced");
    }
}

/// The writes of a sequence that nothing interrupts.
async fn writes_of(sequence: Sequence) -> Vec<String> {
    let (case, mut module) = Case::new(sequence).await;
    module.vault.watch(module.dir.path());
    let watch = Watch::new(module.dir.path(), None);
    for step in 0..2 {
        case.publish(&mut module, step);
        module.tick().await;
    }
    watch.seen()
}

/// With a trust file that cannot be written, the withdrawal removes it. A stop
/// between that and the saved list leaves the older list, which alone would call
/// the catalog verified.
#[tokio::test]
async fn fleet_every_write_after_an_unwritable_trust_file_can_fail() {
    for fault in [Fault::Stop, Fault::Once] {
        for number in 0.. {
            let (case, mut module) = Case::new(Close).await;
            // A folder in its place can neither be replaced nor removed as a file.
            let file = trust::file(&module.store);
            let old = std::fs::read(&file).unwrap();
            let unremovable = number % 2 == 1;
            if unremovable {
                std::fs::remove_file(&file).unwrap();
                std::fs::create_dir(&file).unwrap();
            } else {
                module.signals.catalog_trust.deny_write(Some(file.clone()));
            }
            let watch = Watch::new(module.dir.path(), Some((number / 2, fault)));
            case.publish(&mut module, 0);
            module.tick().await;
            assert_withdrawn(&module.store, &module.signals, b"", WITHDRAWN).await;
            let Some(write) = watch.seen().get(number / 2).cloned() else {
                break;
            };
            drop(watch);
            if unremovable {
                std::fs::remove_dir(&file).unwrap();
                std::fs::write(&file, old).unwrap();
            }
            let learned = !file.exists() || saved_seq(&module.store) > 1;
            module.go_offline();
            let mut module = module.restart(|_| ());
            for _ in 0..2 {
                let at = format!("{fault:?} at {write}, file kept: {unremovable}");
                case.check(&module, learned, &at).await;
                module.tick().await;
            }
            module.fixture.list(2, true, None);
            module.tick().await;
            assert_eq!(on_disk(&module.store).state, CatalogTrustState::Withdrawn);
            assert_withdrawn(&module.store, &module.signals, b"", WITHDRAWN).await;
        }
    }
}
