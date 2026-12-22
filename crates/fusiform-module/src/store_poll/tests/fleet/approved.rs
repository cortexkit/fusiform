//! A catalog that is not the one a cutoff approves is withdrawn, rebuilt from the
//! approved history and verified again, without a person.

use super::{
    trust::{drain_events, on_disk, signer_record, Module, Reads},
    two_versions::{names, version},
    *,
};
use CatalogTrustState::{Verified, Withdrawn};

const REFUSED: &str = "no longer authorized";

/// A module that applied release 2, and then one release for each signer.
async fn applied(signers: &[&str]) -> Module {
    let mut fixture = Fixture::new(KID, KID);
    for &signer in signers {
        fixture.next(signer, None);
    }
    fixture.head(2, signers.last().unwrap());
    let module = Module::new(fixture).await;
    let last = 2 + signers.len() as u64;
    assert_eq!(module.signals.store_applied_release(), Some(last));
    module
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

#[tokio::test]
async fn fleet_approved_history_replaces_releases_past_the_cutoff() {
    // Releases of the other key count as refused too: they build on one that is.
    for signers in [&[KID, KID][..], &[KID, NEW]] {
        for compromised in [false, true] {
            let mut module = applied(signers).await;
            let version = module.store.catalog_version().unwrap();
            let before = on_disk(&module.store);
            close(&module, compromised);
            // The store still publishes the refused releases.
            assert!(!module.tick().await);
            let found = module.assert(Verified, false, Reads::Served).await;
            assert_ne!(found.id, before.id);
            assert_eq!(found.key_list_seq, 2);
            assert_eq!(drain_events(&module.signals), [Withdrawn, Verified]);
            assert_eq!(names(&module.store).len(), 1);
            assert_eq!(cursor(&module.store), 2);
            assert_eq!(module.signals.store_applied_release(), Some(2));
            assert!(module.store.catalog_version().unwrap() > version);
            assert!(module.signals.catalog_fault().is_none());

            // The next poll and a restart keep that result.
            assert!(!module.tick().await);
            let mut module = module.restart(|_| {});
            assert!(!module.tick().await);
            assert_eq!(on_disk(&module.store), found);
            assert_eq!(cursor(&module.store), 2);
        }
    }
}

#[tokio::test]
async fn fleet_approved_history_continues_with_the_next_key() {
    let mut fixture = Fixture::new(KID, KID);
    let before = fixture.snapshot.clone();
    fixture.next(KID, None);
    fixture.next(KID, None);
    fixture.head(2, KID);
    let mut module = Module::new(fixture).await;
    close(&module, true);
    version(&before, "Approved", NEW).publish(&mut module.fixture);
    assert!(
        module.tick().await,
        "{:?}",
        module.signals.store_poll_issue()
    );
    module.assert(Verified, false, Reads::Served).await;
    assert_eq!(drain_events(&module.signals), [Withdrawn, Verified]);
    assert_eq!(names(&module.store)[1..], ["\"Approved\""]);
    assert_eq!(module.signals.store_applied_release(), Some(3));
}

#[tokio::test]
async fn fleet_approved_history_waits_for_the_cutoff_proof() {
    let mut module = applied(&[KID, KID]).await;
    close(&module, false);
    let proof = module.take("/v1/snapshots/2");
    forget_local_files(&module.store);
    for _ in 0..2 {
        assert!(!module.tick().await);
        let trust = module.assert(Withdrawn, true, Reads::Withdrawn).await;
        assert!(trust.reason.contains(REFUSED), "{trust:?}");
        assert_eq!(cursor(&module.store), 4);
    }
    // The start check says the same before the first poll.
    let mut module = module.restart(|_| {});
    let trust = module.assert(Withdrawn, true, Reads::Withdrawn).await;
    module.fixture.object("/v1/snapshots/2", proof);
    assert!(!module.tick().await);
    let found = module.assert(Verified, false, Reads::Served).await;
    assert_ne!(found.id, trust.id);
    assert_eq!(cursor(&module.store), 2);
}

#[tokio::test]
async fn fleet_approved_history_survives_a_failed_rebuild_and_a_restart() {
    let mut module = applied(&[KID, KID]).await;
    close(&module, true);
    module.poller.machine.free_space = Arc::new(|_| Some(0));
    for _ in 0..2 {
        assert!(!module.tick().await);
        module.assert(Withdrawn, false, Reads::Withdrawn).await;
        assert_eq!(cursor(&module.store), 4);
        assert_eq!(module.poller.retry.failures, 1);
    }
    let lost = on_disk(&module.store);
    let mut module = module.restart(|_| {});
    assert!(!module.tick().await);
    let found = module.assert(Verified, false, Reads::Served).await;
    assert_ne!(found.id, lost.id);
    assert_eq!(cursor(&module.store), 2);
}

#[tokio::test]
async fn fleet_approved_history_never_drops_permitted_releases() {
    // Release 3 has a permitted signer and builds on the approved history.
    let mut fixture = Fixture::new(KID, KID);
    fixture.next(NEW, None);
    let before = fixture.snapshot.clone();
    fixture.next(KID, None);
    fixture.head(2, NEW);
    let mut module = Module::new(fixture).await;
    close(&module, true);
    for _ in 0..2 {
        assert!(!module.tick().await);
        module.assert(Withdrawn, false, Reads::Withdrawn).await;
        assert_eq!(cursor(&module.store), 4);
    }
    // The published history reaches release 3 again.
    let fixture = &mut module.fixture;
    fixture.snapshot = before;
    fixture.snapshot.envelope.published_at_ms += 1;
    fixture.next(NEW, None);
    fixture.head(2, NEW);
    assert!(
        module.tick().await,
        "{:?}",
        module.signals.store_poll_issue()
    );
    module.assert(Verified, false, Reads::Served).await;
    assert_eq!(module.signals.store_applied_release(), Some(4));
}

#[tokio::test]
async fn fleet_approved_history_replaces_another_version_than_the_cutoff_names() {
    for published in [true, false] {
        let mut fixture = Fixture::new(KID, KID);
        let before = fixture.snapshot.clone();
        version(&before, "Applied", KID).publish(&mut fixture);
        fixture.next(NEW, None);
        fixture.head(2, NEW);
        let mut module = Module::new(fixture).await;
        let trust = on_disk(&module.store);

        let approved = version(&before, "Approved", KID);
        approved.approve(&mut module.fixture);
        module
            .fixture
            .compromised_list(approved.cutoff(&module.fixture));
        if !published {
            module.take("/v1/head");
        }
        assert_eq!(module.tick().await, published);
        let found = module.assert(Verified, false, Reads::Served).await;
        assert_ne!(found.id, trust.id);
        assert_eq!(drain_events(&module.signals), [Withdrawn, Verified]);
        let expected = ["\"Approved\"", "\"Mini 4\""];
        let expected = &expected[..if published { 2 } else { 1 }];
        assert_eq!(names(&module.store)[1..], *expected);
        assert!(module.signals.catalog_fault().is_none());
    }
}

#[tokio::test]
async fn fleet_approved_history_follows_when_the_archive_names_a_refused_signer() {
    let module = applied(&[KID, KID]).await;
    close(&module, false);
    // An active key can name the refused release as the head.
    module.fixture.head(2, NEW);
    let mut module = module.restart(|store| {
        std::fs::remove_file(signer_record(store)).unwrap();
    });
    assert!(!module.tick().await);
    module.assert(Verified, false, Reads::Served).await;
    assert_eq!(cursor(&module.store), 2);
}
