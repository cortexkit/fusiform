//! Stop the module at each of its writes, make one of them fail, or let one work
//! and return an error, and look at what it says afterwards: offline, then with the
//! correct files published. After a stop, also lose or restore one of the things that
//! this computer keeps, while the daemon still hands out the older key list.
//!
//! These things hold at every point. Nothing that this computer has learned to be
//! refused is answered or reported verified. In the end every computer has the
//! catalog of a fresh one, copies of refused releases are no longer called good, and
//! there was at most one installation more than without the interruption.

use std::path::Path;

use super::{
    daemon::Daemon,
    damaged::{damage, Backup, Damage, Missing, Older, PLACES, VAULT},
    module::{assert_same_record, change_price, price, Vault, STATE, STORE, TRUST},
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
    /// A key change drops the last of two new releases, which may not be stored yet.
    Overtaken,
    /// The approved history jumps over the applied release of a permitted key.
    Skipped,
    /// The cutoff of a retired key names another version of a release that a
    /// permitted key signed, and whose history that key signed too.
    OtherCutoff,
    /// A new build has another root, whose list has a lower sequence. The rows were
    /// changed too, so that the old state stays for a whole installation.
    NewRoot,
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

fn json(dir: &Path, name: &str) -> Value {
    let bytes = std::fs::read(dir.join(name)).unwrap_or_default();
    serde_json::from_slice(&bytes).unwrap_or_default()
}

struct Case {
    sequence: Sequence,
    /// The published state at release 2.
    before: Snapshot,
    other: Option<Version>,
}

impl Case {
    async fn new(sequence: Sequence) -> (Self, Module) {
        let mut fixture = Fixture::new(KID, KID).with_base_plan_price();
        let before = fixture.snapshot.clone();
        if sequence == OtherCutoff {
            version(&before, "Applied", NEW).approve(&mut fixture);
        }
        let mut module = if sequence == Install {
            fixture.list(1, false, None);
            Module::start(fixture, tempfile::tempdir().unwrap())
        } else {
            Module::new(fixture).await
        };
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
            Skipped => {
                module.fixture.close(true);
                module.fixture.next(NEW, None);
                module.fixture.head(2, NEW);
                assert!(module.tick().await, "{}", module.issue());
            }
            OtherCutoff => other = Some(version(&before, "Other", NEW)),
            Changed => module = module.restart(change_price),
            NewRoot => {
                module.fixture.list(5, false, None);
                assert!(module.tick().await);
                module.fixture.root = ("replacement-fixture-root", 26);
                module.fixture.list(1, false, None);
                module = module.restart(change_price);
            }
            Install | Update | Retire | Overtaken => (),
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
        match (self.sequence, step) {
            (Update, 0) => {
                fixture.next(KID, Some("2026-11-21"));
                fixture.next(KID, Some("2026-11-23"));
                fixture.head(2, KID);
            }
            (Update, 1) => {
                fixture.next(KID, Some("2026-11-25"));
                fixture.head(5, KID);
                module.set_update_limit(0);
            }
            (Retire, 0) => {
                let cutoff = fixture.next(NEW, Some("2026-11-21"));
                fixture.next(NEW, None);
                fixture.head(3, NEW);
                fixture.list(2, true, cutoff);
            }
            (Recover, 0) => {
                fixture.close(true);
                publish_approved(fixture, &self.before, NEW);
            }
            (SecondWithdrawal, 0) => {
                fixture.close(true);
                publish_approved(fixture, &self.before, NEW);
                module.take(PROOF);
            }
            (Close, 0) => {
                fixture.list(2, true, None);
            }
            (Conflict, 0) => self.other.as_ref().unwrap().publish(fixture),
            (Overtaken, 0) => {
                fixture.next(NEW, Some("2026-11-21"));
                fixture.next(KID, None);
                fixture.head(2, KID);
            }
            (SecondWithdrawal | Conflict | Overtaken, 1) | (Skipped | OtherCutoff, 0) => {
                self.publish_all(module);
            }
            _ => (),
        }
    }

    /// What the store publishes in the end.
    fn publish_all(&self, module: &mut Module) {
        let fixture = &mut module.fixture;
        if let Some(other) = &self.other {
            other.approve(fixture);
        }
        match self.sequence {
            OtherCutoff => {
                let cutoff = fixture.cutoff_at(3);
                fixture.list(2, true, Some(cutoff));
            }
            Skipped => publish_approved(fixture, &self.before, NEW),
            Overtaken => {
                if !fixture
                    .replies
                    .lock()
                    .unwrap()
                    .contains_key("/v1/snapshots/3")
                {
                    self.publish(module, 0);
                    return self.publish_all(module);
                }
                fixture.back_to(3);
                fixture.head(3, NEW);
                let cutoff = fixture.cutoff_at(3);
                fixture.list(2, true, Some(cutoff));
            }
            SecondWithdrawal => {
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
            _ => (),
        }
    }

    fn refused_rows(&self, module: &Module) -> bool {
        if module.store.latest_store_release().unwrap().is_none() {
            return false;
        }
        let names = module.names();
        let has = |name: &str| names.iter().any(|known| known == name);
        match self.sequence {
            Recover | SecondWithdrawal | Close | Skipped => has("\"Mini 3\"") || has("\"Mini 4\""),
            Overtaken => has("\"Mini 4\""),
            Conflict | OtherCutoff => has("\"Applied\""),
            Changed | NewRoot => price(module) != 2000,
            Install | Update | Retire => false,
        }
    }

    /// Whether anything on this computer says that the applied releases are not
    /// approved. A computer that stopped before its first write knows nothing.
    fn learned(&self, dir: &Path, vault: &Vault) -> bool {
        let (public, state) = (json(dir, TRUST), json(dir, STATE));
        let vault = vault.bytes().unwrap_or_default();
        let vault: Value = serde_json::from_slice(&vault).unwrap_or_default();
        let withdrawn = [&public, &state].map(|trust| trust["state"] == "withdrawn");
        let refuted = withdrawn.contains(&true) || vault["next"]["refuted"] == true;
        let lists = [
            &public["key_list_seq"],
            &state["keys"]["list_seq"],
            &vault["list_seq"],
        ];
        match self.sequence {
            Recover | SecondWithdrawal | Close | Overtaken => {
                refuted || lists.iter().any(|seq| seq.as_u64() > Some(1))
            }
            Conflict => refuted || state["conflict"] != Value::Null,
            Skipped | OtherCutoff => refuted,
            Changed | NewRoot => true,
            Install | Update | Retire => false,
        }
    }

    /// The same for this process, which knows more than its files do. `wrote` says that
    /// this sequence has made a write.
    fn learned_here(&self, module: &Module, wrote: bool) -> bool {
        match self.sequence {
            Conflict => module.is_refuted() || module.fault().is_some(),
            // The list is an old one, so the first write is about the contradiction.
            Skipped => wrote,
            OtherCutoff => module.is_refuted(),
            // The list came with the second step.
            Overtaken => self.learned(module.dir.path(), &module.vault),
            _ => true,
        }
    }

    /// `old` is the trust id of copies with refused releases, if only that tells
    /// whether the public file is about them.
    async fn check(&self, module: &Module, learned: bool, old: Option<&str>, at: &str) {
        let served = matches!(module.read().await, HandlerOutcome::Response(_));
        // While two versions are open, the file stays as it is and only reads wait.
        // Changed rows are this computer's own problem in the same way.
        let own = matches!(self.sequence, Conflict | Changed | NewRoot) && !module.is_refuted();
        let named = !own
            && module.trust_file().exists()
            && module.public().state == Verified
            && old.is_none_or(|old| module.public().id == old);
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
    async fn finish(
        &self,
        module: &mut Module,
        old: Option<&str>,
        fresh: Option<&Value>,
        at: &str,
    ) {
        self.publish_all(module);
        for minutes in [1, 1, 2, 5, 10] {
            module.tick().await;
            let learned = self.learned(module.dir.path(), &module.vault);
            self.check(module, learned, old, at).await;
            module.machine.pass(minutes);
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
        match fresh {
            Some(fresh) => assert_same_record(&module.vault.record(), fresh, at),
            None => module.assert_like_a_fresh_one(at).await,
        }
    }
}

type Loss = (&'static str, Damage);

struct Outcome {
    /// The write that the fault was about.
    write: String,
    installed: usize,
    record: Value,
}

/// Run the sequence, with one write that `fault` is about, and after a stop with one
/// thing lost. Without `usual`, the outcome of the uninterrupted sequence, it is
/// compared with a fresh computer. Returns `None` if there was no such write.
async fn run(
    sequence: Sequence,
    plan: Option<(usize, Fault)>,
    loss: Option<Loss>,
    usual: Option<&Outcome>,
) -> Option<Outcome> {
    let (case, mut module) = Case::new(sequence).await;
    let vault = Arc::clone(&module.vault);
    let mut old = None;
    if loss.is_some() {
        module = module.restart(|dir| old = Some(Backup::read(dir, &vault)));
    }
    let old_list = module.fixture.replies.lock().unwrap()[LIST].body.clone();
    let id = (sequence != Install).then(|| module.public().id);
    let before = module.installations();
    vault.watch(module.dir.path());
    let watch = Watch::new(module.dir.path(), plan);
    let number = plan.map_or(usize::MAX, |(number, _)| number);
    let stop = plan.is_some_and(|(_, fault)| fault == Fault::Stop);
    // Other programs can have copies of what the vault once recorded.
    let mut recorded = sequence != Overtaken;
    for step in 0..2 {
        case.publish(&mut module, step);
        module.tick().await;
        recorded |= vault.bytes().is_some() && vault.release() == 4;
        if stop && watch.seen().len() > number {
            break;
        }
        let at = format!("{sequence:?}, {plan:?}, step {step}");
        let learned = case.learned_here(&module, !watch.seen().is_empty());
        case.check(&module, learned, None, &at).await;
        module.machine.pass(1);
    }
    let write = watch.seen().get(number).cloned();
    let mut installed = module.installations() - before;
    if plan.is_some() && write.is_none() {
        return None;
    }
    let at = format!("{sequence:?}, {plan:?} ({write:?}), {loss:?}");
    drop(watch);

    // A restored database can hold refused rows although all the rest is about the
    // approved ones.
    let old_id = id.as_deref().filter(|_| loss == Some((STORE, Older)));
    if stop {
        let online = module.go_offline();
        let mut learned = false;
        module = module.restart(|dir| {
            if let Some((place, kind)) = loss {
                damage(dir, &vault, old.as_ref().unwrap(), place, kind);
            }
            learned = case.learned(dir, &vault);
            learned |= sequence == Skipped && loss.is_none() && number > 0;
        });
        module.assert_reads_wait(&at).await;
        if loss.is_some() {
            let daemon = Daemon::new();
            daemon.offer(&old_list);
            module.poller.use_daemon_lists(daemon);
        }
        for _ in 0..2 {
            module.tick().await;
            case.check(&module, learned, old_id, &format!("{at}, offline"))
                .await;
        }
        module.go_online(online);
    }
    let before = if stop { 0 } else { before + installed };
    // A stopped update has not seen the second publication.
    let fresh = usual.filter(|_| sequence != Update);
    let fresh = fresh.map(|usual| &usual.record);
    case.finish(&mut module, old_id, fresh, &at).await;
    installed += module.installations() - before;

    let refused = !matches!(
        sequence,
        Install | Update | Retire | Close | Changed | NewRoot
    );
    if refused && recorded && loss.is_none_or(|(place, _)| place != VAULT) {
        assert_ne!(Some(module.public().id), id, "{at}: the old copies");
    }
    if loss.is_none() && !matches!(sequence, Changed | NewRoot) {
        assert_eq!(module.fault(), None, "{at}");
    }

    // What it wrote in the end is enough for the next start without a network.
    module.go_offline();
    let mut module = module.restart(|_| ());
    module.tick().await;
    let learned = case.learned(module.dir.path(), &vault);
    case.check(&module, learned, None, &at).await;
    let reads = if sequence == Close {
        Reads::Withdrawn
    } else {
        Reads::Served
    };
    module.assert_reads(reads).await;
    Some(Outcome {
        write: write.unwrap_or_default(),
        installed,
        record: serde_json::from_slice(&vault.bytes().unwrap_or_default()).unwrap_or_default(),
    })
}

async fn every_write(sequence: Sequence, expected: &[&str]) {
    let usual = run(sequence, None, None, None).await.unwrap();
    for fault in [Fault::Stop, Fault::Once, Fault::Unanswered] {
        let mut writes = Vec::new();
        loop {
            let plan = Some((writes.len(), fault));
            let Some(outcome) = run(sequence, plan, None, Some(&usual)).await else {
                break;
            };
            let (write, installed) = (outcome.write, outcome.installed);
            assert!(
                installed <= usual.installed + 1,
                "{sequence:?}, {fault:?} at {write}: {installed} installations"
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

/// A stop at every write, and then one thing is gone or from before the sequence.
async fn every_stop_and_loss(sequence: Sequence) {
    let usual = run(sequence, None, None, None).await.unwrap();
    for place in PLACES {
        for kind in [Missing, Older] {
            let mut number = 0;
            loop {
                let plan = Some((number, Fault::Stop));
                let loss = Some((place, kind));
                let Some(outcome) = run(sequence, plan, loss, Some(&usual)).await else {
                    break;
                };
                let (write, installed) = (outcome.write, outcome.installed);
                assert!(
                    installed <= usual.installed + 2,
                    "{sequence:?}, {write}, {place} {kind:?}: {installed} installations"
                );
                number += 1;
            }
            assert!(number > 2, "{sequence:?}: {number} writes");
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

#[tokio::test]
async fn fleet_every_write_of_an_overtaken_update_can_fail() {
    every_write(Overtaken, &["put vault", "commit store.db", "scratch"]).await;
}

#[tokio::test]
async fn fleet_every_write_of_a_jump_over_the_applied_release_can_fail() {
    every_write(Skipped, &["put vault", "scratch", "after commit"]).await;
}

#[tokio::test]
async fn fleet_every_write_for_a_cutoff_with_another_version_can_fail() {
    every_write(OtherCutoff, &["put vault", "scratch", "after commit"]).await;
}

#[tokio::test]
async fn fleet_every_write_of_a_root_change_can_fail() {
    let writes = [
        "replace catalog-trust.json",
        "replace catalog-state.json",
        "put vault",
        "scratch",
    ];
    every_write(NewRoot, &writes).await;
}

#[tokio::test]
async fn fleet_every_stop_and_loss_during_a_recovery() {
    every_stop_and_loss(Recover).await;
}

#[tokio::test]
async fn fleet_every_stop_and_loss_during_a_final_withdrawal() {
    every_stop_and_loss(Close).await;
}

#[tokio::test]
async fn fleet_every_stop_and_loss_during_a_conflict() {
    every_stop_and_loss(Conflict).await;
}

#[tokio::test]
async fn fleet_every_stop_and_loss_during_a_jump_over_the_applied_release() {
    every_stop_and_loss(Skipped).await;
}

#[tokio::test]
async fn fleet_every_stop_and_loss_during_a_root_change() {
    every_stop_and_loss(NewRoot).await;
}
