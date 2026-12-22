//! The key list drives the trust file that other programs read, also when a build
//! brings another root or a newer list.

use crate::files::faults::{Fault, Watch};

use super::*;

#[tokio::test]
async fn fleet_trust_key_list_renewal_advances_the_sequence_and_keeps_the_id() {
    let mut module = Module::new(Fixture::new(KID, KID)).await;
    let before = module.public();
    module.fixture.list(2, false, None);
    assert!(module.tick().await);
    let renewed = module.assert(Verified, false, Reads::Served).await;
    let expected = CatalogTrust {
        key_list_seq: 2,
        ..before
    };
    assert_eq!(renewed, expected);
    assert_eq!(module.saved_seq(), 2);
    assert!(module.events().is_empty());
}

#[tokio::test]
async fn fleet_trust_closed_keys_of_other_purposes_never_touch_the_catalog() {
    let other = |purpose: &str, seed: u8, state: &str| {
        json!({
            "purpose": purpose,
            "key_id": KID,
            "public_key": hex::encode(key(seed).verifying_key().as_bytes()),
            "state": state,
        })
    };
    let mut module = Module::new(Fixture::new(KID, KID)).await;
    let before = module.public();
    // The other keys even share the model signer's name.
    let keys = [
        model_key(KID, false, None),
        model_key(NEW, false, None),
        other("release-index", 61, "compromised"),
        other("harness-versions", 62, "retired"),
        other("future-purpose", 63, "compromised"),
    ];
    module.fixture.serve_keys(2, &keys);
    for _ in 0..2 {
        assert!(module.tick().await, "{}", module.issue());
        module.assert_served(2).await;
        assert_eq!(module.public().id, before.id);
        module = module.restart(|_| {});
    }
}

const NEW_ROOT: (&str, u8) = ("replacement-fixture-root", 26);

impl Module {
    /// Install a build with another root, which carries the list `keys`. The store
    /// publishes no list of that root yet.
    fn change_root(mut self, seq: u64, keys: &[Value]) -> Self {
        self.take(LIST);
        self.fixture.root = NEW_ROOT;
        self.fixture.bundled = Some(self.fixture.sign_keys(seq, keys));
        self.restart(|_| {})
    }

    fn serve_under_old_root(&mut self, seq: u64, keys: &[Value]) {
        self.fixture.root = (ROOT, 25);
        self.fixture.serve_keys(seq, keys);
        self.fixture.root = NEW_ROOT;
    }

    async fn at_sequence_five() -> Self {
        let mut module = Self::new(Fixture::new(KID, KID)).await;
        module.fixture.list(5, false, None);
        assert!(module.tick().await);
        assert_eq!(module.public().key_list_seq, 5);
        module
    }
}

fn keys(closed: bool) -> [Value; 2] {
    [model_key(KID, closed, None), model_key(NEW, false, None)]
}

#[tokio::test]
async fn fleet_trust_new_root_keeps_the_id_of_a_catalog_that_still_verifies() {
    let module = Module::at_sequence_five().await;
    let before = module.public();
    let mut module = module.change_root(1, &keys(false));
    assert!(!module.tick().await, "the store has no list of this root");
    let trust = module.assert(Verified, false, Reads::Served).await;
    let expected = CatalogTrust {
        key_list_seq: 1,
        ..before
    };
    assert_eq!(trust, expected);

    // The old root has no say any more, not even with a higher sequence.
    module.serve_under_old_root(6, &keys(true));
    assert!(!module.tick().await);
    module.assert_served(2).await;
    assert_eq!(module.public(), trust);

    module.fixture.serve_keys(2, &keys(false));
    assert!(module.tick().await);
    let renewed = module.assert(Verified, false, Reads::Served).await;
    assert_eq!((renewed.id, renewed.key_list_seq), (trust.id, 2));
    assert_eq!(module.installations(), 0);
}

#[tokio::test]
async fn fleet_trust_new_root_withdraws_a_catalog_that_no_longer_verifies() {
    // Under another root, even the same sequence is a different list.
    for seq in [1, 5] {
        let module = Module::at_sequence_five().await;
        let before = module.public();
        let mut module = module.change_root(seq, &keys(true));
        assert!(!module.tick().await);
        let withdrawn = module.assert(Withdrawn, false, Reads::Withdrawn).await;
        assert_ne!(withdrawn.id, before.id);
        assert_eq!(withdrawn.key_list_seq, seq);

        // The old root cannot bring the catalog back.
        module.serve_under_old_root(6, &keys(false));
        for _ in 0..2 {
            assert!(!module.tick().await);
            module = module.restart(|_| {});
            let kept = module.assert(Withdrawn, false, Reads::Withdrawn).await;
            assert_eq!(kept, withdrawn);
        }
    }
}

#[tokio::test]
async fn fleet_trust_new_root_can_end_a_withdrawal_from_a_higher_old_sequence() {
    let mut module = Module::at_sequence_five().await;
    module.fixture.list(6, true, None);
    assert!(!module.tick().await);
    let withdrawn = module.assert(Withdrawn, false, Reads::Withdrawn).await;
    assert_eq!(withdrawn.key_list_seq, 6);

    let mut module = module.change_root(1, &keys(false));
    let kept = module.assert(Withdrawn, false, Reads::Withdrawn).await;
    assert_eq!(kept.id, withdrawn.id);
    assert!(!module.tick().await);
    let recovered = module.assert(Verified, false, Reads::Served).await;
    assert_ne!(recovered.id, withdrawn.id);
    assert_eq!(recovered.key_list_seq, 1);
}

#[tokio::test]
async fn fleet_trust_newer_bundled_list_is_judged_before_anything_is_served() {
    let mut module = Module::new(Fixture::new(KID, KID)).await;
    module.go_offline();
    module.fixture.bundled = Some(module.fixture.sign_keys(2, &keys(true)));
    let mut module = module.restart(|_| {});
    module.assert_reads(Reads::Unavailable).await;
    assert!(!module.tick().await);
    let withdrawn = module.assert(Withdrawn, false, Reads::Withdrawn).await;
    assert_eq!(withdrawn.key_list_seq, 2);
    assert_eq!(module.saved_seq(), 2);
}

/// A missing file stops every program that reads it. A build with another root must
/// not cause that, wherever it is interrupted.
#[tokio::test]
async fn fleet_trust_new_root_keeps_the_file_at_every_stop() {
    for number in 0.. {
        let mut module = Module::at_sequence_five()
            .await
            .change_root(1, &keys(false));
        let id = module.public().id;
        let plan = Some((number, Fault::Stop));
        module.vault.watch(module.dir.path());
        let watch = Watch::new(module.dir.path(), plan);
        assert!(!module.tick().await);
        let written = watch.seen().len();
        drop(watch);
        let mut module = module.restart(|_| {});
        assert_eq!(module.public().id, id, "stop at write {number}");
        assert!(!module.tick().await);
        module.assert_served(2).await;
        assert_eq!((module.public().id, module.public().key_list_seq), (id, 1));
        if written <= number {
            assert!(number > 3, "{number} writes");
            break;
        }
    }
}
