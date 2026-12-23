//! Stop the module at each of its writes, make one of them fail, or let one work
//! and return an error, and look at what it says afterwards: offline, then with the
//! correct files published. After a stop, also lose or restore some of the things that
//! this computer keeps, while the daemon still hands out the older key list.
//!
//! These things hold at every point. Nothing that this computer has learned to be
//! refused is answered or reported verified. In the end every computer has the
//! catalog of a fresh one, copies of refused releases are no longer called good, and
//! there were at most a few installations more than without the interruption.

use std::{collections::BTreeMap, path::Path};

use super::{
    daemon::Daemon,
    damaged::{damage, Backup, Damage, Missing, Older, PLACES, VAULT},
    module::{assert_same_record, change_price, folder, price, Vault, STATE, STORE, TRUST},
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
    /// The same on a computer that has dropped another version before.
    SkippedAgain,
    /// The same, and then a replica of the store still continues the dropped release.
    Lagging,
    /// The cutoff of a retired key names another version of a release that a
    /// permitted key signed, and whose history that key signed too.
    OtherCutoff,
    /// A release has two versions, and then a cutoff before it drops both.
    BothDropped,
    /// The vault lost its record. A planned key change drops the applied releases.
    Unrecorded,
    /// The key of a version that was replaced before is closed without a cutoff, and
    /// a cutoff drops the version in use too.
    ClosedObsolete,
    /// A thief's history replaces an honest release. Then a cutoff names that one.
    Returned,
    /// A new build has another root, whose list has a lower sequence. The rows were
    /// changed too, so that the old state stays for a whole installation.
    NewRoot,
}
use Sequence::*;

const PROOF: &str = "/v1/snapshots/2";

/// Publish what follows `before` after later releases were dropped.
fn publish_approved(fixture: &mut Fixture, before: &Snapshot, signed_by: &str, number: u64) {
    fixture.snapshot = before.clone();
    let snapshot = before.envelope.release;
    let key = signer(signed_by);
    let name = format!("Approved {number}");
    let mut release = next_release_with_name(&mut fixture.snapshot, &key, &name);
    release.envelope.release = number;
    release.signatures = sign_envelope(&release.envelope, signed_by, &key).unwrap();
    fixture.snapshot.envelope = release.envelope.clone();
    fixture.snapshot.signatures = release.signatures.clone();
    let bytes = serde_json::to_vec(&release).unwrap();
    fixture.object(&format!("/v1/releases/{number}"), bytes);
    fixture.head(snapshot, signed_by);
}

fn three_keys(closed: &[(&str, &str, Option<Value>)]) -> [Value; 3] {
    [KID, NEW, LATER_CUTOFF_KEY].map(|kid| {
        let found = closed.iter().find(|(closed, ..)| *closed == kid);
        let cutoff = found.and_then(|(.., cutoff)| cutoff.clone());
        let mut key = model_key(kid, found.is_some(), cutoff);
        if let Some((_, state, _)) = found {
            key["state"] = json!(state);
        }
        key
    })
}

fn json(bytes: Option<&Vec<u8>>) -> Value {
    bytes.map_or(Value::Null, |bytes| {
        serde_json::from_slice(bytes).unwrap_or_default()
    })
}

/// The files of this computer and its vault, without the rows.
type Kept = BTreeMap<&'static str, Vec<u8>>;

fn kept(dir: &Path, vault: &Vault) -> Kept {
    let files = [STATE, TRUST].map(|name| (name, std::fs::read(dir.join(name)).ok()));
    let all = files.into_iter().chain([(VAULT, vault.bytes())]);
    all.filter_map(|(name, bytes)| Some((name, bytes?)))
        .collect()
}

/// What this computer has heard about the releases it applied.
#[derive(Clone, Copy, Debug)]
struct Known {
    /// They are refused, or at least contested.
    learned: bool,
    /// They are refused, so other programs must stop using their copies.
    decided: bool,
}

struct Case {
    sequence: Sequence,
    /// The published state at release 2.
    before: Snapshot,
    applied: Option<Version>,
    other: Option<Version>,
    /// What the store served before the sequence, and its newest release.
    lagging: BTreeMap<String, Response>,
    newest: Snapshot,
}

async fn ticks(module: &mut Module) {
    for _ in 0..2 {
        module.tick().await;
        module.machine.pass(1);
    }
    assert_eq!(module.issue(), "");
}

impl Case {
    async fn new(sequence: Sequence) -> (Self, Module) {
        let mut fixture = Fixture::new(KID, KID).with_base_plan_price();
        let before = fixture.snapshot.clone();
        if sequence == OtherCutoff {
            version(&before, "Applied", NEW).attest(&mut fixture);
            fixture.head(3, NEW);
        }
        let mut module = if sequence == Install {
            fixture.list(1, false, None);
            Module::start(fixture, folder())
        } else {
            Module::new(fixture).await
        };
        let mut applied = None;
        let mut other = None;
        match sequence {
            Recover | SecondWithdrawal | Close | SkippedAgain | Unrecorded => {
                for _ in 0..2 {
                    module.fixture.next(KID, None);
                }
                module.fixture.head(2, KID);
                ticks(&mut module).await;
            }
            Conflict | Returned => {
                let version = |name, kid| Some(version(&before, name, kid));
                applied = version("Applied", KID);
                applied.as_ref().unwrap().publish(&mut module.fixture);
                ticks(&mut module).await;
                other = version("Other", if sequence == Returned { NEW } else { KID });
            }
            Skipped | Lagging => {
                module.fixture.close(true);
                module.fixture.next(NEW, None);
                module.fixture.head(2, NEW);
                ticks(&mut module).await;
            }
            BothDropped => {
                module.fixture.next(KID, None);
                module.fixture.next(NEW, None);
                module.fixture.head(2, NEW);
                ticks(&mut module).await;
            }
            ClosedObsolete => {
                module.fixture.serve_keys(2, &three_keys(&[]));
                version(&before, "Applied", LATER_CUTOFF_KEY).publish(&mut module.fixture);
                ticks(&mut module).await;
                let other = version(&before, "Other", NEW);
                other.publish(&mut module.fixture);
                assert!(!module.tick().await);
                other.approve(&mut module.fixture);
                ticks(&mut module).await;
                assert_eq!(module.names()[1..], ["\"Other\"", "\"Mini 4\""]);
            }
            OtherCutoff => other = Some(version(&before, "Other", NEW)),
            Changed => module = module.restart(change_price),
            NewRoot => {
                module.fixture.list(5, false, None);
                ticks(&mut module).await;
                module.fixture.root = ("replacement-fixture-root", 26);
                module.fixture.list(1, false, None);
                module = module.restart(change_price);
            }
            Install | Update | Retire | Overtaken => (),
        }
        if sequence == SkippedAgain {
            module.fixture.close(true);
            publish_approved(&mut module.fixture, &before, NEW, 6);
            ticks(&mut module).await;
        }
        if sequence == Unrecorded {
            module.vault.set(None);
            module = module.restart(|_| ());
        }
        let lagging = module.fixture.replies.lock().unwrap().clone();
        let case = Self {
            sequence,
            before,
            applied,
            other,
            lagging,
            newest: module.fixture.snapshot.clone(),
        };
        (case, module)
    }

    fn steps(&self) -> usize {
        if self.sequence == Returned {
            3
        } else {
            2
        }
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
            (SecondWithdrawal, 0) => {
                fixture.close(true);
                publish_approved(fixture, &self.before, NEW, 6);
                module.take(PROOF);
            }
            (Close, 0) => {
                fixture.list(2, true, None);
            }
            (Conflict | Returned, 0) => self.other.as_ref().unwrap().publish(fixture),
            (Returned, 1) => self.other.as_ref().unwrap().approve(fixture),
            (Overtaken, 0) => {
                fixture.next(NEW, Some("2026-11-21"));
                fixture.next(KID, None);
                fixture.head(2, KID);
            }
            (BothDropped, 0) => {
                // The other version of release 4 also continues release 3.
                fixture.snapshot = self.before.clone();
                fixture.next(KID, None);
                fixture.snapshot.envelope.published_at_ms += 1;
                fixture.next(NEW, None);
                fixture.head(2, NEW);
            }
            (Lagging, 1) => {
                *fixture.replies.lock().unwrap() = self.lagging.clone();
                fixture.snapshot = self.newest.clone();
                fixture.next(NEW, None);
                fixture.head(2, NEW);
            }
            (SecondWithdrawal | Conflict | Overtaken | BothDropped, 1)
            | (Returned, 2)
            | (
                Recover | Skipped | SkippedAgain | Lagging | OtherCutoff | Unrecorded
                | ClosedObsolete,
                0,
            ) => self.publish_all(module),
            _ => (),
        }
    }

    /// What the store publishes in the end.
    fn publish_all(&self, module: &mut Module) {
        let fixture = &mut module.fixture;
        match self.sequence {
            Recover => {
                fixture.close(true);
                publish_approved(fixture, &self.before, NEW, 6);
            }
            Conflict => self.other.as_ref().unwrap().approve(fixture),
            OtherCutoff => {
                self.other.as_ref().unwrap().approve(fixture);
                let cutoff = fixture.cutoff_at(3);
                fixture.list(2, true, Some(cutoff));
            }
            Skipped | Lagging => publish_approved(fixture, &self.before, NEW, 6),
            SkippedAgain => publish_approved(fixture, &self.before, NEW, 8),
            Overtaken => {
                let snapshot = "/v1/snapshots/3";
                if !fixture.replies.lock().unwrap().contains_key(snapshot) {
                    self.publish(module, 0);
                    return self.publish_all(module);
                }
                fixture.back_to(3);
                fixture.head(3, NEW);
                let cutoff = fixture.cutoff_at(3);
                fixture.list(2, true, Some(cutoff));
            }
            BothDropped | Unrecorded => {
                let state = if self.sequence == BothDropped {
                    "compromised"
                } else {
                    "retired"
                };
                let cutoff = fixture.cutoff_two();
                fixture.serve_keys(2, &three_keys(&[(KID, state, Some(cutoff))]));
                fixture.snapshot = self.before.clone();
                fixture.head(2, NEW);
            }
            ClosedObsolete => {
                let closed = [
                    (NEW, "compromised", Some(fixture.cutoff_two())),
                    (LATER_CUTOFF_KEY, "retired", None),
                ];
                fixture.serve_keys(3, &three_keys(&closed));
                fixture.snapshot = self.before.clone();
                fixture.head(2, KID);
            }
            Returned => {
                self.applied.as_ref().unwrap().attest(fixture);
                let closed = [(NEW, "compromised", Some(fixture.cutoff_at(3)))];
                fixture.serve_keys(2, &three_keys(&closed));
                let honest = fixture.snapshot.clone();
                publish_approved(fixture, &honest, LATER_CUTOFF_KEY, 6);
            }
            SecondWithdrawal => {
                // The snapshot is signed again with the same content.
                let fresh = Fixture::new(KID, KID).with_base_plan_price();
                let proof = fresh.replies.lock().unwrap()[PROOF].clone();
                fixture.object(PROOF, proof.body);
                let closed = [
                    (KID, "compromised", Some(fixture.cutoff_two())),
                    (NEW, "compromised", None),
                ];
                fixture.serve_keys(3, &three_keys(&closed));
                publish_approved(fixture, &self.before, LATER_CUTOFF_KEY, 6);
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
            Recover | SecondWithdrawal | Close | Skipped | Lagging => {
                has("\"Mini 3\"") || has("\"Mini 4\"")
            }
            SkippedAgain => ["Mini 3", "Mini 4", "Approved 6"]
                .iter()
                .any(|name| has(&format!("{name:?}"))),
            Overtaken => has("\"Mini 4\""),
            Conflict | OtherCutoff => has("\"Applied\""),
            Returned => has("\"Other\""),
            BothDropped | Unrecorded | ClosedObsolete => module.cursor() > 2,
            Changed | NewRoot => price(module) != 2000,
            Install | Update | Retire => false,
        }
    }

    /// What a poll has heard when it is over.
    fn heard(&self, step: usize) -> Known {
        match self.sequence {
            Overtaken => Known {
                learned: step >= 1,
                decided: step >= 1,
            },
            Returned => Known {
                learned: step >= 2,
                decided: step >= 2,
            },
            Conflict | BothDropped => Known {
                learned: true,
                decided: step >= 1,
            },
            // Changed rows are this computer's own problem. Without a record, a planned
            // key change says nothing against the copies of other programs.
            Changed | NewRoot | Unrecorded => Known {
                learned: true,
                decided: false,
            },
            _ => Known {
                learned: true,
                decided: true,
            },
        }
    }

    /// What is left of that on this computer. Every write in these sequences is about
    /// the refused releases, apart from the two that begin with an update.
    fn remembers(&self, before: &Kept, now: &Kept) -> Known {
        let lists = [
            &json(now.get(TRUST))["key_list_seq"],
            &json(now.get(STATE))["keys"]["list_seq"],
            &json(now.get(VAULT))["list_seq"],
        ];
        let newer = lists.iter().any(|seq| seq.as_u64() > Some(1));
        let withdrawn = [TRUST, STATE].map(|name| json(now.get(name))["state"] == "withdrawn");
        let learned = match self.sequence {
            Overtaken | Returned => newer,
            Changed | NewRoot => true,
            _ => before != now,
        };
        let decided = match self.sequence {
            Conflict => withdrawn.contains(&true),
            BothDropped => newer,
            _ => learned && self.heard(usize::MAX).decided,
        };
        Known { learned, decided }
    }

    /// `old` is the trust id of copies with refused releases, if only that tells
    /// whether the public file is about them.
    async fn check(&self, module: &Module, known: Known, old: Option<&str>, at: &str) {
        let served = matches!(module.read().await, HandlerOutcome::Response(_));
        let named = module.trust_file().exists()
            && module.public().state == Verified
            && old.is_none_or(|old| module.public().id == old);
        assert!(
            !((known.learned && served || known.decided && named) && self.refused_rows(module)),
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
        for (poll, minutes) in [1, 1, 2, 5, 10].into_iter().enumerate() {
            module.tick().await;
            // One poll finds the second version, and the next one reads the history.
            let heard = self.heard(if self.sequence == Conflict { poll } else { 9 });
            self.check(module, heard, old, at).await;
            if module.issue().is_empty() {
                break;
            }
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

/// What goes wrong in one run.
#[derive(Clone, Copy, Debug, Default)]
struct Trouble<'a> {
    /// The write that fails, counted from zero, and how.
    write: Option<(usize, Fault)>,
    /// The process stops after that poll, also if only one write failed.
    stop: bool,
    /// What is lost or restored while it is stopped.
    lost: &'a [Loss],
}

struct Outcome {
    /// The writes until the first stop.
    writes: Vec<String>,
    installed: usize,
    record: Value,
}

/// Run the sequence. Without `usual`, the outcome of the undisturbed sequence, it is
/// compared with a fresh computer. Returns `None` if the write to fail never came.
async fn run(sequence: Sequence, trouble: Trouble<'_>, usual: Option<&Outcome>) -> Option<Outcome> {
    let (case, mut module) = Case::new(sequence).await;
    let vault = Arc::clone(&module.vault);
    let mut old = None;
    if !trouble.lost.is_empty() {
        module = module.restart(|dir| old = Some(Backup::read(dir, &vault)));
    }
    let kept_before = kept(module.dir.path(), &vault);
    let old_list = case.lagging[LIST].body.clone();
    let id = (sequence != Install).then(|| module.public().id);
    let before = module.installations();
    vault.watch(module.dir.path());
    let watch = Watch::new(module.dir.path(), trouble.write);
    let number = trouble.write.map_or(usize::MAX, |(number, _)| number);
    // Other programs can have copies of what the vault once recorded.
    let mut recorded = !matches!(sequence, Overtaken | Returned);
    for step in 0..case.steps() {
        case.publish(&mut module, step);
        module.tick().await;
        let release = vault.bytes().map_or(0, |_| vault.release());
        recorded |= release == 4 || (sequence == Returned && case.refused_rows(&module));
        if trouble.stop && watch.seen().len() > number {
            break;
        }
        let at = format!("{sequence:?}, {trouble:?}, step {step}");
        case.check(&module, case.heard(step), None, &at).await;
        module.machine.pass(1);
    }
    let writes = watch.seen();
    let mut installed = module.installations() - before;
    if trouble.write.is_some() && writes.len() <= number {
        return None;
    }
    let at = format!("{sequence:?}, {trouble:?} ({:?})", writes.get(number));
    drop(watch);
    // What this computer found out has to be in both places before anything is built.
    let state = "replace catalog-state.json";
    if writes.get(number).is_some_and(|write| write == state) {
        let mut later = writes[number + 1..].iter();
        let next = later.find(|write| [state, "scratch store.db"].contains(&write.as_str()));
        assert!(next.is_none_or(|write| write == state), "{at}: {writes:?}");
    }

    // A restored database can hold refused rows although all the rest is about the
    // approved ones.
    let old_id = id
        .as_deref()
        .filter(|_| trouble.lost.contains(&(STORE, Older)));
    if trouble.stop {
        let online = module.go_offline();
        let mut left = Kept::new();
        module = module.restart(|dir| {
            for (place, kind) in trouble.lost {
                damage(dir, &vault, old.as_ref().unwrap(), place, *kind);
            }
            left = kept(dir, &vault);
        });
        let gone = !left.contains_key(STATE) && !left.contains_key(TRUST);
        let mut then = kept_before.clone();
        for (place, _) in trouble.lost {
            then.remove(place);
            left.remove(place);
        }
        let known = case.remembers(&then, &left);
        module.assert_reads_wait(&at).await;
        if !trouble.lost.is_empty() {
            let daemon = Daemon::new();
            daemon.offer(&old_list);
            module.poller.use_daemon_lists(daemon);
        }
        for _ in 0..2 {
            module.tick().await;
            let at = format!("{at}, offline");
            case.check(&module, known, old_id, &at).await;
            // Nothing here can tell that no newer list was used.
            if gone {
                module.assert_reads_wait(&at).await;
            }
        }
        module.go_online(online);
    }
    let before = if trouble.stop { 0 } else { before + installed };
    // A stopped update has not seen the second publication.
    let fresh = usual.filter(|_| sequence != Update);
    let fresh = fresh.map(|usual| &usual.record);
    case.finish(&mut module, old_id, fresh, &at).await;
    installed += module.installations() - before;

    let refused = !matches!(
        sequence,
        Install | Update | Retire | Close | Changed | NewRoot
    );
    if refused && recorded {
        assert_ne!(Some(module.public().id), id, "{at}: the old copies");
    }
    // Without a record, a stop before the commit looks like changed rows.
    let reported = matches!(sequence, Changed | NewRoot | Close | Unrecorded);
    if trouble.lost.is_empty() && !reported {
        assert_eq!(module.fault(), None, "{at}");
    }

    // What it wrote in the end is enough for the next start without a network.
    module.go_offline();
    let mut module = module.restart(|_| ());
    module.tick().await;
    case.check(&module, case.heard(usize::MAX), None, &at).await;
    let reads = if sequence == Close {
        Reads::Withdrawn
    } else {
        Reads::Served
    };
    module.assert_reads(reads).await;
    Some(Outcome {
        writes,
        installed,
        record: json(vault.bytes().as_ref()),
    })
}

async fn undisturbed(sequence: Sequence) -> Outcome {
    let outcome = run(sequence, Trouble::default(), None).await;
    outcome.expect("no write to wait for")
}

/// Let `trouble` happen at every write. `more` installations are allowed.
async fn at_every_write<'a>(
    sequence: Sequence,
    usual: &Outcome,
    more: usize,
    trouble: impl Fn(usize) -> Trouble<'a>,
) -> Vec<String> {
    let mut writes = Vec::new();
    loop {
        let trouble = trouble(writes.len());
        let Some(outcome) = run(sequence, trouble, Some(usual)).await else {
            return writes;
        };
        assert!(
            outcome.installed <= usual.installed + more,
            "{sequence:?}, {trouble:?}: {} installations",
            outcome.installed
        );
        writes.push(outcome.writes[writes.len()].clone());
        assert!(writes.len() < 100, "{writes:?}");
    }
}

async fn every_write(sequence: Sequence, expected: &[&str]) {
    let usual = undisturbed(sequence).await;
    // The replica that lags behind is something new to try.
    let more = if sequence == Lagging { 2 } else { 1 };
    for fault in [Fault::Stop, Fault::Once, Fault::Unanswered] {
        let trouble = |number| Trouble {
            write: Some((number, fault)),
            stop: fault == Fault::Stop,
            lost: &[],
        };
        let writes = at_every_write(sequence, &usual, more, trouble).await;
        for expected in expected {
            let made = writes.iter().any(|write| write.contains(expected));
            assert!(
                made,
                "{sequence:?} never made the write {expected:?}: {writes:?}"
            );
        }
    }
}

/// One write fails, and the process stops at each of the later ones.
async fn every_failure_before_a_stop(sequence: Sequence) {
    let usual = undisturbed(sequence).await;
    for failed in 0.. {
        let trouble = |number| Trouble {
            write: Some((failed, Fault::OnceThenStop(failed + 1 + number))),
            stop: true,
            lost: &[],
        };
        let mut later = 0;
        loop {
            let Some(outcome) = run(sequence, trouble(later), Some(&usual)).await else {
                assert!(failed > 2, "{sequence:?}: {failed} writes");
                return;
            };
            if outcome.writes.len() <= failed + 1 + later {
                break;
            }
            later += 1;
        }
    }
}

const LOSSES: [&[Loss]; 9] = [
    &[(STORE, Missing)],
    &[(STORE, Older)],
    &[(STATE, Missing)],
    &[(STATE, Older)],
    &[(TRUST, Missing)],
    &[(TRUST, Older)],
    &[(VAULT, Missing)],
    &[(VAULT, Older)],
    // The folder of both comes from one backup.
    &[(STATE, Older), (TRUST, Older)],
];

/// A stop at every write, one write that fails before a stop, or a disk that is full
/// from there on. Then something is gone, or from before the sequence.
async fn every_stop_and_loss(sequence: Sequence) {
    assert_eq!(PLACES, [STORE, STATE, TRUST, VAULT]);
    let usual = undisturbed(sequence).await;
    for lost in LOSSES {
        // What was in the files does not matter for the rows, and a full disk only
        // for files that could not be written.
        let faults: &[Fault] = match lost {
            [(STORE, _)] => &[Fault::Stop],
            [(STATE, _), ..] => &[Fault::Stop, Fault::Once, Fault::Full],
            _ => &[Fault::Stop, Fault::Once],
        };
        for &fault in faults {
            let trouble = |number| Trouble {
                write: Some((number, fault)),
                stop: true,
                lost,
            };
            let writes = at_every_write(sequence, &usual, 2, trouble).await;
            assert!(writes.len() > 2, "{sequence:?}: {writes:?}");
        }
    }
}

// Windows opens and flushes files so much slower that all tables together take over
// half an hour there. The rules they check are the same on every system, so Windows
// runs three of them, beside the tests of its own file behaviour.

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
#[cfg_attr(windows, ignore = "a large table; Linux and macOS run it")]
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
#[cfg_attr(windows, ignore = "a large table; Linux and macOS run it")]
async fn fleet_every_write_of_a_second_withdrawal_can_fail() {
    every_write(
        SecondWithdrawal,
        &["replace catalog-trust.json", "put vault"],
    )
    .await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "a large table; Linux and macOS run it")]
async fn fleet_every_write_of_a_final_withdrawal_can_fail() {
    let writes = ["replace catalog-trust.json", "replace catalog-state.json"];
    every_write(Close, &writes).await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "a large table; Linux and macOS run it")]
async fn fleet_every_write_of_an_installation_over_changed_rows_can_fail() {
    every_write(Changed, &["scratch", "after commit"]).await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "a large table; Linux and macOS run it")]
async fn fleet_every_write_of_a_conflict_can_fail() {
    every_write(Conflict, &["replace catalog-state.json", "after commit"]).await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "a large table; Linux and macOS run it")]
async fn fleet_every_write_of_an_overtaken_update_can_fail() {
    every_write(Overtaken, &["put vault", "commit store.db", "scratch"]).await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "a large table; Linux and macOS run it")]
async fn fleet_every_write_of_a_jump_over_the_applied_release_can_fail() {
    every_write(Skipped, &["put vault", "scratch", "after commit"]).await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "a large table; Linux and macOS run it")]
async fn fleet_every_write_for_a_cutoff_with_another_version_can_fail() {
    every_write(OtherCutoff, &["put vault", "scratch", "after commit"]).await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "a large table; Linux and macOS run it")]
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
#[cfg_attr(windows, ignore = "a large table; Linux and macOS run it")]
async fn fleet_every_stop_and_loss_during_a_recovery() {
    every_stop_and_loss(Recover).await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "a large table; Linux and macOS run it")]
async fn fleet_every_stop_and_loss_during_a_final_withdrawal() {
    every_stop_and_loss(Close).await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "a large table; Linux and macOS run it")]
async fn fleet_every_stop_and_loss_during_a_conflict() {
    every_stop_and_loss(Conflict).await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "a large table; Linux and macOS run it")]
async fn fleet_every_stop_and_loss_during_a_root_change() {
    every_stop_and_loss(NewRoot).await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "a large table; Linux and macOS run it")]
async fn fleet_every_write_of_a_second_jump_can_fail() {
    every_write(SkippedAgain, &["put vault", "scratch", "after commit"]).await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "a large table; Linux and macOS run it")]
async fn fleet_every_write_before_a_lagging_replica_can_fail() {
    every_write(Lagging, &["put vault", "scratch", "after commit"]).await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "a large table; Linux and macOS run it")]
async fn fleet_every_write_of_a_dropped_conflict_can_fail() {
    every_write(BothDropped, &["put vault", "scratch", "after commit"]).await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "a large table; Linux and macOS run it")]
async fn fleet_every_write_without_a_record_can_fail() {
    every_write(Unrecorded, &["put vault", "scratch", "after commit"]).await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "a large table; Linux and macOS run it")]
async fn fleet_every_write_after_an_obsolete_key_is_closed_can_fail() {
    every_write(ClosedObsolete, &["put vault", "scratch", "after commit"]).await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "a large table; Linux and macOS run it")]
async fn fleet_every_write_of_a_return_to_the_honest_release_can_fail() {
    every_write(Returned, &["put vault", "scratch", "after commit"]).await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "a large table; Linux and macOS run it")]
async fn fleet_every_failure_before_a_stop_without_a_record() {
    every_failure_before_a_stop(Unrecorded).await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "a large table; Linux and macOS run it")]
async fn fleet_every_failure_before_a_stop_of_a_second_jump() {
    every_failure_before_a_stop(SkippedAgain).await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "a large table; Linux and macOS run it")]
async fn fleet_every_stop_and_loss_during_a_second_jump() {
    every_stop_and_loss(SkippedAgain).await;
}
