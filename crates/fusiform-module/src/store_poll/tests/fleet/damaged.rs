//! What this computer keeps lives in four places: the rows, the state file, the
//! public trust file and the vault record. Each of them can be missing, damaged or
//! from an older time, and so can any two of them.

use std::{collections::BTreeMap, path::Path};

use super::{
    module::{change_price, STATE, STORE, TRUST},
    restart::remove,
    two_versions::version,
    *,
};

pub(super) const VAULT: &str = "vault";
pub(super) const PLACES: [&str; 4] = [STORE, STATE, TRUST, VAULT];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Damage {
    Missing,
    Older,
    Damaged,
}
pub(super) use Damage::*;

/// The content of all four places at one time.
pub(super) struct Backup {
    files: BTreeMap<String, Vec<u8>>,
    vault: Option<Vec<u8>>,
}

impl Backup {
    pub(super) fn read(dir: &Path, vault: &module::Vault) -> Self {
        let mut files = BTreeMap::new();
        for name in [STORE, STATE, TRUST] {
            for suffix in ["", "-wal", "-shm"] {
                let name = format!("{name}{suffix}");
                if let Ok(bytes) = std::fs::read(dir.join(&name)) {
                    files.insert(name, bytes);
                }
            }
        }
        let vault = vault.bytes();
        Self { files, vault }
    }

    pub(super) fn restore(&self, dir: &Path, vault: &module::Vault, place: &str) {
        if place == VAULT {
            return vault.set(self.vault.clone());
        }
        remove(dir, place);
        for (name, bytes) in &self.files {
            if name.starts_with(place) {
                crate::files::replace(&dir.join(name), |file| {
                    std::io::Write::write_all(file, bytes)
                })
                .unwrap();
            }
        }
    }
}

pub(super) fn damage(dir: &Path, vault: &module::Vault, old: &Backup, place: &str, damage: Damage) {
    match (damage, place) {
        (Older, _) => old.restore(dir, vault, place),
        (Missing, VAULT) => vault.set(None),
        (Missing, _) => remove(dir, place),
        (Damaged, VAULT) => vault.set(Some(b"not a record".to_vec())),
        // A database that SQLite cannot open stops the module, so change a row.
        (Damaged, STORE) => change_price(dir),
        (Damaged, _) => std::fs::write(dir.join(place), b"{").unwrap(),
    }
}

/// No damage, every single one, and every pair.
fn cases() -> Vec<Vec<(&'static str, Damage)>> {
    let single = PLACES.map(|place| [Missing, Older, Damaged].map(|damage| (place, damage)));
    let mut cases = vec![Vec::new()];
    for (index, first) in single.iter().enumerate() {
        for first in first {
            cases.push(vec![*first]);
            for second in single[index + 1..].iter().flatten() {
                cases.push(vec![*first, *second]);
            }
        }
    }
    cases
}

/// The computer had the releases of a stolen key, and recovered. What is older is
/// from the time of the theft.
#[tokio::test]
#[cfg_attr(windows, ignore = "a large table; Linux and macOS run it")]
async fn fleet_every_stored_thing_can_be_missing_older_or_damaged() {
    every_stored_thing(false).await;
}

/// The same after a signed history has replaced another version. The key list did not
/// change, so nothing about a list can tell the older files from the newer ones.
#[tokio::test]
#[cfg_attr(windows, ignore = "a large table; Linux and macOS run it")]
async fn fleet_every_stored_thing_can_be_wrong_under_one_list() {
    every_stored_thing(true).await;
}

async fn every_stored_thing(one_list: bool) {
    let mut fixture = Fixture::new(KID, KID).with_base_plan_price();
    let before = fixture.snapshot.clone();
    if one_list {
        version(&before, "Applied", KID).publish(&mut fixture);
    } else {
        for _ in 0..2 {
            fixture.next(KID, None);
        }
        fixture.head(2, KID);
    }
    let module = Module::new(fixture).await;
    let vault = Arc::clone(&module.vault);
    let stolen = module.public().id;
    let mut old = None;
    let mut module = module.restart(|dir| old = Some(Backup::read(dir, &vault)));
    let old = old.unwrap();

    let approved = version(&before, "Approved", NEW);
    if one_list {
        approved.publish(&mut module.fixture);
        assert!(!module.tick().await, "two versions");
        approved.attest(&mut module.fixture);
        module.fixture.head(3, NEW);
    } else {
        module.fixture.close(true);
        approved.publish(&mut module.fixture);
    }
    assert!(module.tick().await, "{}", module.issue());
    module.assert_served(3).await;
    module.assert_like_a_fresh_one("the recovery").await;
    module.events();
    let good = vault.entry();
    let mut new = None;
    module = module.restart(|dir| new = Some(Backup::read(dir, &vault)));
    let new = new.unwrap();
    let online = module.go_offline();

    let cases = cases();
    assert_eq!(cases.len(), 1 + 12 + 54);
    for case in cases {
        module.go_offline();
        let mut module_after = module.restart(|dir| {
            for place in PLACES {
                new.restore(dir, &vault, place);
            }
            for (place, kind) in &case {
                damage(dir, &vault, &old, place, *kind);
            }
        });
        for _ in 0..2 {
            assert!(!module_after.tick().await);
            // Nothing of the thief is answered, and no program is told that the
            // copy it made at that time is good.
            let served = matches!(module_after.read().await, HandlerOutcome::Response(_));
            let approved = module_after.store.latest_store_release().unwrap().is_some()
                && module_after.names().last().unwrap() == "\"Approved\"";
            assert!(!served || approved, "{case:?}: served");
            if let Ok(trust) = fusiform_protocol::read_catalog_trust(&module_after.trust_file()) {
                assert!(
                    trust.state != Verified || trust.id != stolen,
                    "{case:?}: {trust:?}"
                );
            }
            if case.is_empty() {
                module_after.assert_served(3).await;
            }
        }
        assert_eq!(module_after.installations(), 0, "{case:?}: offline");

        module_after.go_online(online.clone());
        let mut polls = 0;
        while !module_after.tick().await {
            polls += 1;
            assert!(polls < 3, "{case:?}: {}", module_after.issue());
        }
        module_after.assert_served(3).await;
        assert_ne!(module_after.public().id, stolen, "{case:?}");
        let entry = vault.entry();
        for field in ["/fingerprint", "/rows", "/chain/documents"] {
            assert_eq!(
                entry.pointer(field),
                good.pointer(field),
                "{case:?}: {field}"
            );
        }
        assert!(module_after.installations() <= 1, "{case:?}");
        module = module_after;
    }
}
