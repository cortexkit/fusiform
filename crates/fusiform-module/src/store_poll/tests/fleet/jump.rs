//! After a compromised key's cutoff, the replacement key continues with a higher
//! release number. Everything that puts releases after one another follows
//! `parent` there, and accepts no other gap.

use super::*;

impl Fixture {
    /// Publish the next release under another number, as after dropped releases.
    pub(super) fn jump(&mut self, kid: &str, number: u64) {
        let mut release = next_named_release(&mut self.snapshot, &signer(kid));
        release.envelope.release = number;
        release.signatures = sign_envelope(&release.envelope, kid, &signer(kid)).unwrap();
        self.snapshot.envelope = release.envelope.clone();
        self.snapshot.signatures = release.signatures.clone();
        let bytes = serde_json::to_vec(&release).unwrap();
        self.object(&format!("/v1/releases/{number}"), bytes);
    }

    /// Close the first key at release 2.
    pub(super) fn close(&self, compromised: bool) {
        let cutoff = self.cutoff_two();
        if compromised {
            self.compromised_list(cutoff);
        } else {
            self.list(2, true, Some(cutoff));
        }
    }
}

/// A computer at release 2, where the first key was closed.
async fn at_the_cutoff(compromised: bool) -> Module {
    let mut module = Module::new(Fixture::new(KID, KID)).await;
    module.fixture.close(compromised);
    module.fixture.head(2, NEW);
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(2).await;
    module.requested();
    module.events();
    module
}

#[tokio::test]
async fn fleet_jump_is_followed_from_the_head_with_the_fewest_requests() {
    let mut module = at_the_cutoff(true).await;
    module.fixture.jump(NEW, 6);
    module.fixture.next(NEW, None);
    module.fixture.head(2, NEW);
    assert!(module.tick().await, "{}", module.issue());
    let walked = ["/v1/releases/7", "/v1/releases/6"];
    assert_eq!(
        module.requested(),
        [&[LIST, "/v1/head"], &walked[..]].concat()
    );
    module.assert_served(7).await;

    // Behind the jump, a poll asks only for the next number again.
    module.fixture.next(NEW, None);
    module.fixture.head(2, NEW);
    assert!(module.tick().await, "{}", module.issue());
    assert_eq!(module.requested(), [LIST, "/v1/head", "/v1/releases/8"]);
    module.assert_served(8).await;

    // A restart needs neither a file nor a replay to judge the gap again.
    module.go_offline();
    let mut module = module.restart(|_| {});
    assert!(!module.tick().await);
    module.assert_served(8).await;
}

#[tokio::test]
async fn fleet_jump_is_found_in_the_signed_history_of_an_installation() {
    let mut module = at_the_cutoff(true).await;
    module.set_update_limit(0);
    let replies = Arc::clone(&module.fixture.replies);
    let body = |path: &str| -> Value {
        serde_json::from_slice(&replies.lock().unwrap()[path].body).unwrap()
    };
    // The publisher closes a day file for good. One that was written again, with the
    // new release at its end, is not what the cutoff approves.
    let before = module.fixture.snapshot.clone();
    let mut day = body(DAY_TWO);
    module.fixture.jump(NEW, 6);
    let releases = day["releases"].as_array_mut().unwrap();
    releases.push(body("/v1/releases/6"));
    let day = serde_json::to_vec(&day).unwrap();
    let closed_day = module.take(DAY_TWO);
    module.fixture.put_snapshot(DAY_TWO, day, NEW, true);
    module.fixture.head(6, NEW);
    assert!(!module.tick().await);
    let issue = module.issue();
    assert!(issue.contains("does not keep the files that the cutoff at release 2 approves"));
    module.assert_served(2).await;

    module.fixture.object(DAY_TWO, closed_day);
    module.fixture.snapshot = before;
    module.fixture.snapshot.envelope.published_at_ms += 86_400_000;
    module.fixture.snapshot.envelope.upstream_observed_at_ms += 86_400_000;
    module.fixture.jump(NEW, 6);
    let day = json!({"day": "2026-11-20", "releases": [body("/v1/releases/6")]});
    let day = serde_json::to_vec(&day).unwrap();
    let path = "/v1/history/days/2026-11-20.json";
    module.fixture.put_snapshot(path, day, NEW, false);
    for _ in 0..3 {
        module.fixture.next(NEW, None);
    }
    module.fixture.head(6, NEW);
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(9).await;
}

#[tokio::test]
async fn fleet_jump_needs_a_compromised_key_with_that_cutoff() {
    // A retired key permits no gap, whoever signed the release after it. A
    // compromised key permits the one at its cutoff, and none later.
    for (compromised, after) in [(false, 2), (true, 3)] {
        let mut module = at_the_cutoff(compromised).await;
        if after == 3 {
            module.fixture.next(NEW, None);
            module.fixture.head(2, NEW);
            assert!(module.tick().await, "{}", module.issue());
        }
        module.fixture.jump(NEW, 6);
        module.fixture.head(2, NEW);
        assert!(!module.tick().await);
        module.assert_served(after).await;

        // The same with a history file that contains the gap.
        let mut numbers = vec![3, 6];
        numbers.retain(|number| *number > 2 && (after == 3 || *number == 6));
        let releases: Vec<Value> = numbers
            .iter()
            .map(|number| {
                let replies = module.fixture.replies.lock().unwrap();
                let body = &replies[&format!("/v1/releases/{number}")].body;
                serde_json::from_slice(body).unwrap()
            })
            .collect();
        let day = json!({"day": "2026-11-20", "releases": releases});
        let path = "/v1/history/days/2026-11-20.json";
        let day = serde_json::to_vec(&day).unwrap();
        module.fixture.put_snapshot(path, day, NEW, false);
        module.fixture.head(6, NEW);
        module.set_update_limit(0);
        module.machine.pass(1);
        assert!(!module.tick().await);
        let refused = module.issue();
        assert!(refused.contains("across a gap"), "{refused}");
        let reason = if compromised {
            "no compromised key"
        } else {
            "not marked compromised"
        };
        assert!(refused.contains(reason), "{refused}");
        module.assert_served(after).await;
    }
}

/// The approved history goes on from the cutoff of the compromised key, so what this
/// computer applied after that cutoff was dropped, although its signer is permitted.
#[tokio::test]
async fn fleet_jump_over_an_applied_release_replaces_it() {
    for restarted in [false, true] {
        let mut module = at_the_cutoff(true).await;
        let before = module.fixture.snapshot.clone();
        module.fixture.next(NEW, None);
        module.fixture.head(2, NEW);
        assert!(module.tick().await, "{}", module.issue());
        let id = module.public().id;
        module.fixture.snapshot = before;
        module.fixture.jump(NEW, 6);
        module.fixture.head(2, NEW);
        if restarted {
            module = module.restart(|_| {});
        }
        assert!(module.tick().await, "{}", module.issue());
        module.assert_served(6).await;
        assert_eq!(module.events(), [Withdrawn, Verified]);
        assert_ne!(module.public().id, id);
        module.assert_like_a_fresh_one("after the jump").await;
    }
}

/// After a key change, the closed key's last release stays the head until the next
/// key publishes something.
#[tokio::test]
async fn fleet_closed_key_leaves_its_last_release_as_the_head() {
    for compromised in [false, true] {
        for refused_releases in [0, 2] {
            let mut fixture = Fixture::new(KID, KID);
            let before = fixture.snapshot.clone();
            for _ in 0..refused_releases {
                fixture.next(KID, None);
            }
            fixture.head(2, KID);
            let mut module = Module::new(fixture).await;
            module.fixture.close(compromised);
            module.fixture.snapshot = before;
            module.fixture.head(2, NEW);
            for _ in 0..2 {
                assert!(module.tick().await, "{}", module.issue());
                module.assert_served(2).await;
                let health = crate::health::report(&module.signals, crate::route::now_ms());
                assert_eq!(health.status, HealthStatus::Ok, "{:?}", health.detail);
            }
            if compromised || refused_releases > 0 {
                assert_eq!(module.events(), [Withdrawn, Verified]);
                assert_eq!(module.installations(), 2);
            } else {
                assert!(module.events().is_empty());
                assert_eq!(module.installations(), 1);
            }
            let mut module = module.restart(|_| {});
            assert!(module.tick().await, "{}", module.issue());
            assert_eq!(module.installations(), 0);

            // Another state under the same number is refused.
            let approved = module.fixture.snapshot.envelope.state_hash;
            module.fixture.snapshot.envelope.state_hash = sha256(b"another state");
            module.fixture.head(2, NEW);
            assert!(!module.tick().await);
            assert!(module.issue().contains("does not match v1/head"));
            module.assert_served(2).await;
            module.fixture.snapshot.envelope.state_hash = approved;
            module.fixture.head(2, NEW);

            // Once a release follows, the same head is a step back like any other.
            let head = module.take("/v1/head");
            let next = if compromised { 6 } else { 3 };
            module.fixture.jump(NEW, next);
            module.fixture.head(2, NEW);
            assert!(module.tick().await, "{}", module.issue());
            module.assert_served(next).await;
            module.fixture.object("/v1/head", head);
            assert!(!module.tick().await);
            assert!(module.issue().contains("moved backwards"));
            module.assert_served(next).await;
        }
    }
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
