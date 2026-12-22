//! After a compromised key's cutoff, the replacement key continues with a higher
//! release number. Everything that puts releases after one another follows
//! `parent` there, and accepts no other gap.

use super::{
    trust::{drain_events, on_disk, Module, Reads},
    *,
};
use CatalogTrustState::{Verified, Withdrawn};

impl Fixture {
    /// Publish the next release under another number, as after dropped releases.
    fn jump(&mut self, kid: &str, number: u64) {
        let mut release = next_named_release(&mut self.snapshot, &signer(kid));
        release.envelope.release = number;
        release.signatures = sign_envelope(&release.envelope, kid, &signer(kid)).unwrap();
        self.snapshot.envelope = release.envelope.clone();
        self.snapshot.signatures = release.signatures.clone();
        let bytes = serde_json::to_vec(&release).unwrap();
        self.object(&format!("/v1/releases/{number}"), bytes);
    }
}

/// Close the first key at release 2.
fn close(module: &Module, compromised: bool) {
    let cutoff = module.fixture.cutoff_two();
    if compromised {
        module.fixture.compromised_list(cutoff);
    } else {
        module.fixture.list(2, true, Some(cutoff));
    }
}

fn cursor(store: &CatalogStore) -> u64 {
    store.latest_store_release().unwrap().unwrap().release
}

fn requested(module: &Module) -> Vec<String> {
    let requests = std::mem::take(&mut *module.fixture.requests.lock().unwrap());
    let paths = requests.into_iter().map(|(path, _)| path);
    paths.filter(|path| path != LIST).collect()
}

fn issue(module: &Module) -> String {
    module
        .signals
        .store_poll_issue()
        .map(|issue| format!("{issue:?}"))
        .unwrap_or_default()
}

/// A computer at release 2 whose store continues with release 6, and the
/// fixture's state at release 2.
async fn at_the_cutoff(compromised: bool) -> (Module, Snapshot) {
    let module = Module::new(Fixture::new(KID, KID)).await;
    close(&module, compromised);
    let before = module.fixture.snapshot.clone();
    (module, before)
}

#[tokio::test]
async fn fleet_jump_is_followed_from_the_head_with_the_fewest_requests() {
    let (mut module, _) = at_the_cutoff(true).await;
    module.fixture.jump(NEW, 6);
    module.fixture.next(NEW, None);
    module.fixture.head(2, NEW);
    requested(&module);
    assert!(module.tick().await, "{}", issue(&module));
    assert_eq!(cursor(&module.store), 7);
    let walked = requested(&module);
    let releases = walked
        .iter()
        .filter(|path| path.starts_with("/v1/releases"));
    let releases: Vec<_> = releases.map(String::as_str).collect();
    assert_eq!(releases, ["/v1/releases/7", "/v1/releases/6"]);

    // Behind the jump, a poll asks only for the next number again.
    module.fixture.next(NEW, None);
    module.fixture.head(2, NEW);
    requested(&module);
    assert!(module.tick().await, "{}", issue(&module));
    assert_eq!(requested(&module), ["/v1/head", "/v1/releases/8"]);
    module.assert(Verified, false, Reads::Served).await;

    // A restart proves the rows on both sides of the gap from local files.
    let mut module = module.restart(|_| {});
    assert!(module.tick().await, "{}", issue(&module));
    assert_eq!(cursor(&module.store), 8);
    module.assert(Verified, false, Reads::Served).await;
    assert!(module.signals.catalog_fault().is_none());
}

#[tokio::test]
async fn fleet_jump_uses_the_snapshot_when_the_walk_is_too_long() {
    let (mut module, _) = at_the_cutoff(true).await;
    module.fixture.jump(NEW, 6);
    // The release falls on the day that a signed file already covers. The cutoff
    // is proven from the local copy of the older file.
    let replies = Arc::clone(&module.fixture.replies);
    let body = |path: &str| -> Value {
        serde_json::from_slice(&replies.lock().unwrap()[path].body).unwrap()
    };
    let mut day = body(DAY_TWO);
    let releases = day["releases"].as_array_mut().unwrap();
    releases.push(body("/v1/releases/6"));
    let day = serde_json::to_vec(&day).unwrap();
    module.fixture.put_snapshot(DAY_TWO, day.clone(), NEW, true);
    for _ in 0..3 {
        module.fixture.next(NEW, None);
    }
    module.fixture.head(6, NEW);
    module.poller.walk_limit = 3;
    assert!(module.tick().await, "{}", issue(&module));
    assert_eq!(cursor(&module.store), 9);
    let archive = Archive::beside(module.store.path());
    let copy = day_copy(&module.fixture, DAY_TWO);
    assert_eq!(archive.read(&copy), Some(day));
    module.assert(Verified, false, Reads::Served).await;
}

#[tokio::test]
async fn fleet_jump_needs_a_compromised_key_with_that_cutoff() {
    // A retired key permits no gap, whoever signed the release after it. A
    // compromised key permits the one at its cutoff, and none later.
    for (compromised, after) in [(false, 2), (true, 3)] {
        let (mut module, _) = at_the_cutoff(compromised).await;
        if after == 3 {
            module.fixture.next(NEW, None);
        }
        module.fixture.jump(NEW, 6);
        module.fixture.head(2, NEW);
        assert!(!module.tick().await);
        assert_eq!(cursor(&module.store), 2);

        // The same with a history file that contains the gap.
        let releases: Vec<Value> = (3..=6)
            .filter_map(|number| {
                let replies = module.fixture.replies.lock().unwrap();
                let reply = replies.get(&format!("/v1/releases/{number}"))?;
                Some(serde_json::from_slice(&reply.body).unwrap())
            })
            .collect();
        let mut day: Value =
            serde_json::from_slice(&module.fixture.replies.lock().unwrap()[DAY_TWO].body).unwrap();
        day["releases"].as_array_mut().unwrap().extend(releases);
        let day = serde_json::to_vec(&day).unwrap();
        module.fixture.put_snapshot(DAY_TWO, day, NEW, true);
        module.fixture.head(6, NEW);
        assert!(!module.tick().await);
        let refused = issue(&module);
        assert!(refused.contains("across a gap"), "{refused}");
        let reason = if compromised {
            "no compromised key"
        } else {
            "not marked compromised"
        };
        assert!(refused.contains(reason), "{refused}");
        assert_eq!(cursor(&module.store), 2);
        module.assert(Verified, false, Reads::Served).await;
    }
}

#[tokio::test]
async fn fleet_jump_past_a_permitted_release_is_an_ordinary_error() {
    // Release 3 has a permitted signer, but the published chain leaves it out.
    let (mut module, before) = at_the_cutoff(true).await;
    module.fixture.next(NEW, None);
    module.fixture.head(2, NEW);
    assert!(module.tick().await, "{}", issue(&module));
    let trust = on_disk(&module.store);
    drain_events(&module.signals);
    module.fixture.snapshot = before;
    module.fixture.jump(NEW, 6);
    module.fixture.head(2, NEW);
    for (restarted, reason) in [
        (false, "v1/releases/4"),
        (true, "published archive omits applied release 3"),
    ] {
        if restarted {
            module = module.restart(|_| {});
        }
        assert!(!module.tick().await);
        let refused = issue(&module);
        assert!(refused.contains(reason), "{refused}");
        assert_eq!(cursor(&module.store), 3);
        assert_eq!(on_disk(&module.store).id, trust.id);
        assert!(drain_events(&module.signals).is_empty());
    }
}

#[tokio::test]
async fn fleet_jump_waits_at_the_cutoff_while_the_store_names_it_as_the_head() {
    wait_at_the_cutoff(true).await;
}

/// After a planned key change the retired key's last release stays the head
/// until the next key publishes something.
#[tokio::test]
async fn fleet_retired_key_leaves_its_last_release_as_the_head() {
    wait_at_the_cutoff(false).await;
}

async fn wait_at_the_cutoff(compromised: bool) {
    for refused_releases in [0, 2] {
        let mut fixture = Fixture::new(KID, KID);
        let before = fixture.snapshot.clone();
        for _ in 0..refused_releases {
            fixture.next(KID, None);
        }
        fixture.head(2, KID);
        let mut module = Module::new(fixture).await;
        close(&module, compromised);
        module.fixture.snapshot = before;
        module.fixture.head(2, NEW);
        let mut module = {
            for _ in 0..2 {
                assert!(module.tick().await, "{}", issue(&module));
                assert_eq!(cursor(&module.store), 2);
                module.assert(Verified, false, Reads::Served).await;
                let health = crate::health::report(&module.signals, crate::route::now_ms());
                assert_eq!(health.status, HealthStatus::Ok, "{:?}", health.detail);
            }
            let events = drain_events(&module.signals);
            if compromised || refused_releases > 0 {
                assert_eq!(events, [Withdrawn, Verified]);
            } else {
                assert!(events.is_empty(), "{events:?}");
            }
            module.restart(|_| {})
        };
        assert!(module.tick().await, "{}", issue(&module));

        // A computer that starts now ends at the same release.
        let dir = tempfile::tempdir().unwrap();
        let store = module.fixture.store(&dir);
        let (mut poller, signals) = module.fixture.start(&store);
        assert!(
            poller.poll_tick(&store, &signals).await,
            "{:?}",
            signals.store_poll_issue()
        );
        assert_eq!(cursor(&store), 2);

        // Another state under the same number is still refused.
        let approved = module.fixture.snapshot.envelope.state_hash;
        module.fixture.snapshot.envelope.state_hash = sha256(b"another state");
        module.fixture.head(2, NEW);
        assert!(!module.tick().await);
        assert!(issue(&module).contains("different state hash"));
        module.fixture.snapshot.envelope.state_hash = approved;
        module.fixture.head(2, NEW);

        // Once a release follows, the same head is a step back like any other.
        let head = module.fixture.replies.lock().unwrap()["/v1/head"]
            .body
            .clone();
        let next = if compromised { 6 } else { 3 };
        module.fixture.jump(NEW, next);
        module.fixture.head(2, NEW);
        assert!(module.tick().await, "{}", issue(&module));
        assert_eq!(cursor(&module.store), next);
        module.fixture.object("/v1/head", head);
        assert!(!module.tick().await);
        assert!(issue(&module).contains("moved backwards"));
        module.assert(Verified, false, Reads::Served).await;
    }
}

#[tokio::test]
async fn fleet_jump_downloads_again_what_a_dropped_release_left_behind() {
    let (mut module, before) = at_the_cutoff(true).await;
    assert!(!module.tick().await, "the head still has the closed signer");
    // A crash can leave a dropped release whose number is used again.
    let mut dropped = before.clone();
    let mut stale = next_release_with_name(&mut dropped, &signer(KID), "Dropped");
    stale.envelope.release = 6;
    stale.signatures = sign_envelope(&stale.envelope, KID, &signer(KID)).unwrap();
    let archive = Archive::beside(module.store.path());
    archive
        .save("v1/releases/6", &serde_json::to_vec(&stale).unwrap()[..])
        .unwrap();
    module.fixture.jump(NEW, 6);
    module.fixture.head(2, NEW);
    assert!(!module.tick().await);
    assert_eq!(cursor(&module.store), 2);
    assert!(module.tick().await, "{}", issue(&module));
    assert_eq!(cursor(&module.store), 6);
    module.assert(Verified, false, Reads::Served).await;
}

#[tokio::test]
async fn pinned_key_poller_requests_the_same_files_as_ever() {
    let mut fixture = Fixture::new(KID, KID);
    let dir = tempfile::tempdir().unwrap();
    let store = fixture.store(&dir);
    let keys = ReleaseKeys::from([(KID.into(), signer(KID).verifying_key())]);
    let mut poller = StorePoller::new(fixture.url.clone(), keys.clone()).unwrap();
    let mut seen = Vec::new();
    let requested = Arc::clone(&fixture.requests);
    let mut poll = async |poller: &mut StorePoller, expected: u64| {
        assert_eq!(poller.poll(&store).await.unwrap(), expected);
        let requests = std::mem::take(&mut *requested.lock().unwrap());
        seen.push(
            requests
                .into_iter()
                .map(|(path, _)| path)
                .collect::<Vec<_>>(),
        );
    };
    poll(&mut poller, 2).await;
    poll(&mut poller, 2).await;
    fixture.next(KID, None);
    fixture.next(KID, None);
    fixture.head(2, KID);
    poll(&mut poller, 4).await;
    let mut poller = StorePoller::new(fixture.url.clone(), keys).unwrap();
    fixture.next(KID, None);
    fixture.head(2, KID);
    poll(&mut poller, 5).await;
    let release = |number: u64| format!("/v1/releases/{number}");
    assert_eq!(
        seen,
        [
            vec![
                "/v1/head".to_owned(),
                "/v1/snapshots/2".into(),
                release(1),
                "/v1/history/base.json".into(),
                DAY_TWO.into(),
            ],
            vec!["/v1/head".into()],
            vec!["/v1/head".into(), release(3), release(4)],
            vec![
                "/v1/head".into(),
                "/v1/snapshots/2".into(),
                release(3),
                release(4),
                release(5),
            ],
        ]
    );
}
