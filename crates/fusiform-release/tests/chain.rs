//! Which release may follow which, given the compromised keys' cutoffs.

use fusiform_release::{Hash, Jumps, ReleaseEnvelope, build_release, build_release_with_jumps};
use serde_json::json;

const OLD: &str = "stolen-key";
const SECOND: &str = "second-stolen-key";

/// The state after each release is different, so its number can stand for it.
fn state(release: u64) -> Hash {
    let mut bytes = [0; 32];
    bytes[..8].copy_from_slice(&release.to_be_bytes());
    Hash::from_bytes(bytes)
}

fn envelope(release: u64, parent: impl Into<Option<u64>>) -> ReleaseEnvelope {
    serde_json::from_value(json!({
        "format": "ck-models-release/v1", "release": release, "parent": parent.into(),
        "published_at_ms": 910, "upstream_observed_at_ms": 905,
        "upstream_hash": state(0), "curation_version": 4, "curation_hash": state(0),
        "state_hash": state(release), "change_hash": state(0),
    }))
    .unwrap()
}

fn compromised(cutoffs: &[(&str, u64)]) -> Jumps {
    Jumps::new(
        cutoffs
            .iter()
            .map(|(kid, release)| (kid.to_string(), *release, state(*release))),
    )
}

fn refusal(jumps: &Jumps, next: &ReleaseEnvelope, previous: &ReleaseEnvelope) -> String {
    jumps
        .check_follows(next, Some(previous))
        .expect_err("accepted a release that does not follow")
        .to_string()
}

#[test]
fn a_release_follows_the_one_before_it_without_any_key_list() {
    let none = Jumps::none();
    none.check_follows(&envelope(1, None), None).unwrap();
    none.check_follows(&envelope(2, 1), Some(&envelope(1, None)))
        .unwrap();
    assert_eq!(
        none.check_follows(&envelope(2, 1), None)
            .unwrap_err()
            .to_string(),
        "release 2 has parent 1, but no release was verified before it"
    );
    assert_eq!(
        refusal(&none, &envelope(1, None), &envelope(2, 1)),
        "release 1 has no parent, but the last verified release is 2"
    );
    assert_eq!(
        refusal(&none, &envelope(1061, 1052), &envelope(1052, 1051)),
        "release 1061 cannot follow parent 1052 across a gap: \
         no compromised key has its cutoff at release 1052"
    );
}

#[test]
fn a_compromised_cutoff_permits_the_jump_and_nothing_else() {
    let jumps = compromised(&[(OLD, 1052)]);
    let cutoff = envelope(1052, 1051);
    let jump = envelope(1061, 1052);
    jumps.check_follows(&jump, Some(&cutoff)).unwrap();
    jumps
        .check_follows(&envelope(1062, 1061), Some(&jump))
        .unwrap();

    // Retired instead of compromised.
    let retired = Jumps::none().with_retired([(OLD.to_owned(), 1052)]);
    assert_eq!(
        refusal(&retired, &jump, &cutoff),
        "release 1061 cannot follow parent 1052 across a gap: \
         key \"stolen-key\" closed at release 1052 but is not marked compromised"
    );
    // No cutoff at the parent.
    assert_eq!(
        refusal(&jumps, &envelope(1061, 1051), &envelope(1051, 1050)),
        "release 1061 cannot follow parent 1051 across a gap: \
         no compromised key has its cutoff at release 1051"
    );
    // The parent has another state than the cutoff names.
    let mut other = cutoff.clone();
    other.state_hash = state(7);
    assert_eq!(
        refusal(&jumps, &jump, &other),
        format!(
            "release 1061 cannot follow parent 1052 across a gap: \
             the parent's state hash is {}, but the cutoff of key \"stolen-key\" names {}",
            state(7),
            state(1052)
        )
    );
    // Good releases up to another key's cutoff lie inside the gap.
    let two = compromised(&[(OLD, 1052), (SECOND, 1100)]);
    assert_eq!(
        refusal(&two, &envelope(1101, 1052), &cutoff),
        "release 1101 cannot follow parent 1052 across a gap: \
         the cutoff of compromised key \"second-stolen-key\" at release 1100 lies between them"
    );
    // The parent is not the last release that was verified.
    assert_eq!(
        refusal(&jumps, &jump, &envelope(1060, 1059)),
        "release 1061 has parent 1052, but the last verified release is 1060"
    );
}

#[test]
fn two_recoveries_follow_each_other() {
    // The second key's cutoff can be the very release that made the first jump.
    for second in [1061, 1100] {
        let jumps = compromised(&[(OLD, 1052), (SECOND, second)]);
        let mut previous = envelope(1052, 1051);
        for release in (1061..=second).chain(1110..=1111) {
            let next = envelope(release, previous.release);
            jumps
                .check_follows(&next, Some(&previous))
                .unwrap_or_else(|err| panic!("second cutoff {second}: {err}"));
            previous = next;
        }
    }
}

#[test]
fn an_envelope_alone_is_held_to_the_part_of_the_rule_it_can_decide() {
    let jumps = compromised(&[(OLD, 1052), (SECOND, 1100)]);
    for (release, parent) in [(1052, 1051), (1061, 1052), (1110, 1100)] {
        jumps.check_parent(&envelope(release, parent)).unwrap();
    }
    for (release, parent) in [(1061, 1051), (1101, 1052)] {
        assert!(jumps.check_parent(&envelope(release, parent)).is_err());
    }
    assert!(Jumps::none().check_parent(&envelope(1061, 1052)).is_err());
}

#[test]
fn the_release_builder_jumps_only_with_a_permitting_key_list() {
    let first: fusiform_release::Release = serde_json::from_slice(include_bytes!(
        "../fixtures/release-format-v1/chain/release-1.json"
    ))
    .unwrap();
    let mut parent = first.envelope;
    parent.release = 1052;
    parent.parent = Some(1051);
    let mut curation = first.change.curation_set.unwrap();
    curation.version += 1;
    let summary = serde_json::to_vec(&json!({
        "base_upstream_hash": parent.upstream_hash, "ops": [],
        "upstream_hash": parent.upstream_hash,
    }))
    .unwrap();
    let curation = serde_json::to_vec(&curation).unwrap();
    let parent_bytes = serde_json::to_vec(&parent).unwrap();
    let (published, observed) = (parent.published_at_ms + 1, parent.upstream_observed_at_ms);

    let refused = build_release(
        &summary,
        &curation,
        &parent_bytes,
        1061,
        published,
        observed,
    )
    .unwrap_err();
    assert_eq!(refused.class, "invalid_parent");
    assert!(refused.detail.contains("no compromised key"), "{refused}");

    let build = |state_hash| {
        build_release_with_jumps(
            &summary,
            &curation,
            &parent_bytes,
            1061,
            published,
            observed,
            &Jumps::new([(OLD.to_owned(), 1052, state_hash)]),
        )
    };
    let built: serde_json::Value =
        serde_json::from_slice(&build(parent.state_hash).unwrap()).unwrap();
    assert_eq!(built["envelope"]["release"], 1061);
    assert_eq!(built["envelope"]["parent"], 1052);
    assert_eq!(build(state(7)).unwrap_err().class, "invalid_parent");
}
