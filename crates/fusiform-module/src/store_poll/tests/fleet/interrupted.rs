//! Stop the module at each of its writes, make one of them fail, or let one work
//! and return an error, and look at what it says afterwards: offline, then with the
//! correct files published.
//!
//! These things hold at every point. Nothing that this computer has learned to be
//! refused is answered or reported verified. In the end every computer has the
//! catalog of a fresh one, after at most one installation more than without the
//! interruption.

use super::{
    module::{change_price, price},
    two_versions::{version, Version},
    *,
};
use crate::files::faults::{Fault, Watch};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Sequence {
    /// The first installation.
    Install,
    /// New releases, and then an installation beside the catalog in use.
    Update,
    /// A planned key change with a cutoff past the applied release.
    Retire,
    /// The key of the applied releases is compromised. They are withdrawn, dropped
    /// and followed by a release with a higher number.
    Recover,
    /// The snapshot of the first cutoff is missing. Meanwhile a second key falls.
    SecondWithdrawal,
    /// The key of the applied releases is closed without a cutoff.
    Close,
    /// The stored rows were changed while the module was stopped.
    Changed,
    /// The applied release has a second version, and the history names that one.
    Conflict,
}
use Sequence::*;

const PROOF: &str = "/v1/snapshots/2";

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
        let fixture = Fixture::new(KID, KID).with_base_plan_price();
        let mut module = if sequence == Install {
            fixture.list(1, false, None);
            Module::start(fixture, tempfile::tempdir().unwrap())
        } else {
            Module::new(fixture).await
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
            Changed => module = module.restart(change_price),
            Install | Update | Retire => (),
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
        match (self.sequence, step) {
            (Update, 0) => {
                module.fixture.next(KID, Some("2026-11-21"));
                module.fixture.next(KID, Some("2026-11-23"));
                module.fixture.head(2, KID);
            }
            (Update, 1) => {
                module.set_update_limit(0);
                module.fixture.next(KID, Some("2026-11-25"));
                module.fixture.head(5, KID);
            }
            (Retire, 0) => {
                let cutoff = module.fixture.next(NEW, Some("2026-11-21"));
                module.fixture.next(NEW, None);
                module.fixture.head(3, NEW);
                module.fixture.list(2, true, cutoff);
            }
            (Recover, 0) => {
                module.fixture.close(true);
                publish_approved(&mut module.fixture, &self.before, NEW);
            }
            (SecondWithdrawal, 0) => {
                module.fixture.close(true);
                publish_approved(&mut module.fixture, &self.before, NEW);
                module.take(PROOF);
            }
            (SecondWithdrawal, 1) => self.publish_all(module),
            (Close, 0) => {
                module.fixture.list(2, true, None);
            }
            (Conflict, 0) => self.other.as_ref().unwrap().publish(&mut module.fixture),
            (Conflict, 1) => self.other.as_ref().unwrap().approve(&mut module.fixture),
            _ => (),
        }
    }

    /// What the store publishes in the end.
    fn publish_all(&self, module: &mut Module) {
        let fixture = &mut module.fixture;
        if let Some(other) = &self.other {
            other.approve(fixture);
        }
        if self.sequence != SecondWithdrawal {
            return;
        }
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

    fn refused_rows(&self, module: &Module) -> bool {
        let names = module.names();
        let has = |name: &str| names.iter().any(|known| known == name);
        match self.sequence {
            Recover | SecondWithdrawal | Close => has("\"Mini 3\"") || has("\"Mini 4\""),
            Conflict => has("\"Applied\""),
            Changed => price(module) != 2000,
            Install | Update | Retire => false,
        }
    }

    /// Whether anything on this computer says that the applied releases are not
    /// approved. A computer that stopped before its first write knows nothing.
    fn learned(&self, module: &Module) -> bool {
        match self.sequence {
            Recover | SecondWithdrawal | Close => {
                !module.trust_file().exists()
                    || module.public().key_list_seq > 1
                    || module.saved_seq() > 1
                    || module.vault.record()["list_seq"] != 1
            }
            Conflict => module.state()["conflict"] != Value::Null,
            Changed => true,
            Install | Update | Retire => false,
        }
    }

    async fn check(&self, module: &Module, learned: bool, at: &str) {
        let served = matches!(module.read().await, HandlerOutcome::Response(_));
        // While two versions are open, the file stays as it is and only reads wait.
        // Changed rows are this computer's own problem in the same way.
        let named = matches!(self.sequence, Recover | SecondWithdrawal | Close)
            && module.trust_file().exists()
            && module.public().state == Verified;
        assert!(
            !(learned && (served || named) && self.refused_rows(module)),
            "{at}: refused releases, served: {served}, named verified: {named}"
        );
        let trust = module.signals.catalog_trust.snapshot();
        let verified = trust.is_some_and(|trust| trust.trust.state == Verified);
        assert!(!served || verified, "{at}: served without a trust state");
    }

    /// A few polls with the correct files, and the catalog is that of a fresh
    /// computer.
    async fn finish(&self, module: &mut Module, at: &str) {
        self.publish_all(module);
        for _ in 0..4 {
            module.tick().await;
            self.check(module, self.learned(module), at).await;
            module.machine.pass(1);
        }
        if self.sequence == Close {
            assert_eq!(module.public().state, Withdrawn, "{at}");
            return;
        }
        let issue = module.issue();
        assert_eq!(module.public().state, Verified, "{at}: {issue}");
        assert_eq!(issue, "", "{at}");
        module.assert_reads(Reads::Served).await;
        assert!(!self.refused_rows(module), "{at}");
        if self.sequence != Changed {
            assert_eq!(module.fault(), None, "{at}");
        }
        module.assert_like_a_fresh_one(at).await;
    }
}

/// Run the sequence, with one write that `fault` is about. Returns that write, if
/// there was one, and the number of installations.
async fn run(sequence: Sequence, plan: Option<(usize, Fault)>) -> (Option<String>, usize) {
    let (case, mut module) = Case::new(sequence).await;
    let before = module.installations();
    module.vault.watch(module.dir.path());
    let watch = Watch::new(module.dir.path(), plan);
    let number = plan.map_or(usize::MAX, |(number, _)| number);
    let stop = plan.is_some_and(|(_, fault)| fault == Fault::Stop);
    for step in 0..2 {
        case.publish(&mut module, step);
        module.tick().await;
        if stop && watch.seen().len() > number {
            break;
        }
        // This process knows more than its files do.
        let learned = !matches!(sequence, Conflict) || module.fault().is_some();
        let at = format!("{sequence:?}, {plan:?}, step {step}");
        case.check(&module, learned, &at).await;
        module.machine.pass(1);
    }
    let write = watch.seen().get(number).cloned();
    let mut installed = module.installations() - before;
    if plan.is_some() && write.is_none() {
        return (None, installed);
    }
    let at = format!("{sequence:?}, {plan:?} ({write:?})");
    drop(watch);

    if stop {
        let online = module.go_offline();
        module = module.restart(|_| ());
        let learned = case.learned(&module);
        for _ in 0..2 {
            case.check(&module, learned, &format!("{at}, offline"))
                .await;
            module.tick().await;
        }
        case.check(&module, learned, &format!("{at}, offline"))
            .await;
        module.go_online(online);
    }
    let before = if stop { 0 } else { before + installed };
    case.finish(&mut module, &at).await;
    installed += module.installations() - before;

    // What it wrote in the end is enough for the next start without a network.
    module.go_offline();
    let mut module = module.restart(|_| ());
    module.tick().await;
    case.check(&module, case.learned(&module), &at).await;
    let reads = if sequence == Close {
        Reads::Withdrawn
    } else {
        Reads::Served
    };
    module.assert_reads(reads).await;
    (write, installed)
}

async fn every_write(sequence: Sequence, expected: &[&str]) {
    let (_, usual) = run(sequence, None).await;
    for fault in [Fault::Stop, Fault::Once, Fault::Unanswered] {
        let mut writes = Vec::new();
        while let (Some(write), installed) = run(sequence, Some((writes.len(), fault))).await {
            assert!(
                installed <= usual + 1,
                "{sequence:?}, {fault:?} at {write}: {installed} installations, not {usual}"
            );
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
    let writes = ["put vault", "commit store.db", "replace catalog-trust.json"];
    every_write(Install, &writes).await;
}

#[tokio::test]
async fn fleet_every_write_of_an_update_can_fail() {
    every_write(Update, &["put vault", "after commit", "scratch"]).await;
}

#[tokio::test]
async fn fleet_every_write_of_a_planned_key_change_can_fail() {
    every_write(Retire, &["put vault", "replace catalog-state.json"]).await;
}

#[tokio::test]
async fn fleet_every_write_of_a_recovery_can_fail() {
    let writes = [
        "replace catalog-trust.json",
        "replace catalog-state.json",
        "put vault",
        "after commit",
        "catalog version",
    ];
    every_write(Recover, &writes).await;
}

#[tokio::test]
async fn fleet_every_write_of_a_second_withdrawal_can_fail() {
    every_write(
        SecondWithdrawal,
        &["replace catalog-trust.json", "put vault"],
    )
    .await;
}

#[tokio::test]
async fn fleet_every_write_of_a_final_withdrawal_can_fail() {
    let writes = ["replace catalog-trust.json", "replace catalog-state.json"];
    every_write(Close, &writes).await;
}

#[tokio::test]
async fn fleet_every_write_of_an_installation_over_changed_rows_can_fail() {
    every_write(Changed, &["scratch", "after commit"]).await;
}

#[tokio::test]
async fn fleet_every_write_of_a_conflict_can_fail() {
    every_write(Conflict, &["replace catalog-state.json", "after commit"]).await;
}
