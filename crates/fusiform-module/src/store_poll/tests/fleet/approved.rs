//! A catalog that is not the one a cutoff approves is withdrawn, replaced by the
//! approved history and verified again, without a person.

use super::{two_versions::version, *};

/// A module that applied release 2, and then one release for each signer, and the
/// published state at release 2.
async fn applied(signers: &[&str]) -> (Module, Snapshot) {
    let mut fixture = Fixture::new(KID, KID);
    let before = fixture.snapshot.clone();
    for &signer in signers {
        fixture.next(signer, None);
    }
    fixture.head(2, signers.last().unwrap());
    let module = Module::new(fixture).await;
    assert_eq!(module.cursor(), 2 + signers.len() as u64);
    (module, before)
}

#[tokio::test]
async fn fleet_approved_history_replaces_releases_past_the_cutoff() {
    // Releases of the other key go as well: they build on one that is refused.
    for signers in [&[KID, KID][..], &[KID, NEW]] {
        for compromised in [false, true] {
            let (mut module, before) = applied(signers).await;
            let id = module.public().id;
            module.fixture.close(compromised);
            // The store still publishes the refused releases.
            assert!(!module.tick().await);
            let withdrawn = module.assert(Withdrawn, true, Reads::Withdrawn).await;
            assert!(
                withdrawn.reason.contains("past the cutoff"),
                "{withdrawn:?}"
            );

            module.fixture.snapshot = before.clone();
            module.fixture.head(2, NEW);
            assert!(module.tick().await, "{}", module.issue());
            module.assert_served(2).await;
            let found = module.public();
            assert!(found.id != id && found.id != withdrawn.id);
            assert_eq!(found.key_list_seq, 2);
            assert_eq!(module.events(), [Withdrawn, Verified]);
            assert_eq!(module.names().len(), 1);
            assert!(module.fault().is_none());

            // The next poll and a restart keep that result.
            assert!(module.tick().await);
            let mut module = module.restart(|_| {});
            assert!(module.tick().await);
            assert_eq!(module.public(), found);
            module.assert_served(2).await;
        }
    }
}

#[tokio::test]
async fn fleet_approved_history_continues_with_the_next_key() {
    let (mut module, before) = applied(&[KID, KID]).await;
    module.fixture.close(true);
    version(&before, "Approved", NEW).publish(&mut module.fixture);
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(3).await;
    assert_eq!(module.events(), [Withdrawn, Verified]);
    assert_eq!(module.names()[1..], ["\"Approved\""]);
}

#[tokio::test]
async fn fleet_approved_history_waits_for_the_cutoff_and_for_disk_space() {
    let (mut module, before) = applied(&[KID, KID]).await;
    module.fixture.close(false);
    module.fixture.snapshot = before;
    module.fixture.head(2, NEW);
    let proof = module.take("/v1/snapshots/2");
    assert!(!module.tick().await);
    let withdrawn = module.assert(Withdrawn, true, Reads::Withdrawn).await;
    // A restart says the same before its first poll.
    let mut module = module.restart(|_| {});
    let kept = module.assert(Withdrawn, true, Reads::Withdrawn).await;
    assert_eq!(kept, withdrawn);

    module.fixture.object("/v1/snapshots/2", proof);
    module.machine.set_free(0);
    module.requested();
    assert!(!module.tick().await);
    assert_eq!(
        module.requested(),
        [LIST, "/v1/head"],
        "nothing was downloaded"
    );
    assert_eq!(module.public(), withdrawn);
    assert_eq!(module.cursor(), 4, "nothing was replaced");
    let fault = module.fault().unwrap();
    assert!(fault.contains("bytes of free disk space, not 0"), "{fault}");
    module.machine.pass(60);
    assert!(!module.tick().await);
    assert_eq!(module.installations(), 0, "there is still no room");
    module.machine.set_free(u64::MAX);
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(2).await;
    assert_ne!(module.public().id, withdrawn.id);
    assert!(module.fault().is_none());
}

#[tokio::test]
async fn fleet_approved_history_replaces_another_version_than_the_cutoff_names() {
    for compromised in [false, true] {
        let mut fixture = Fixture::new(KID, KID);
        let before = fixture.snapshot.clone();
        version(&before, "Applied", KID).publish(&mut fixture);
        let mut module = Module::new(fixture).await;
        let id = module.public().id;
        let approved = version(&before, "Approved", KID);
        approved.approve(&mut module.fixture);
        let cutoff = approved.cutoff(&module.fixture);
        if compromised {
            module.fixture.compromised_list(cutoff);
        } else {
            module.fixture.list(2, true, Some(cutoff));
        }
        assert!(module.tick().await, "{}", module.issue());
        module.assert_served(4).await;
        assert_ne!(module.public().id, id);
        assert_eq!(module.events(), [Withdrawn, Verified]);
        assert_eq!(module.names()[1..], ["\"Approved\"", "\"Mini 4\""]);
    }
}
