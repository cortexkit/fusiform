use std::sync::Arc;

use fusiform_release::{
    apply_genesis, fact_hash, project_received_curation, state_hash, upstream_state_hash,
    validate_upstream_key, verify_envelope, ChangeOp, Hash, Jumps, ProviderFacts, ReceivedCuration,
    Release, ReleaseEnvelope, Snapshot, Upstream, UpstreamHasher,
};
use serde_json::Value;

use super::{step, ReleaseKeys};

pub(super) type SignedRelease = Release<Value>;
pub(super) type SignedSnapshot = Snapshot<Value>;

// Bump when a loader changes which signed curation rows it understands. The rows
// in fusiform-curate/fixtures/reader-acceptance.json show such a change, and
// ACCEPTED_AT_REVISION records what each revision reads of them. A store
// whose skipped entries were recorded under an older revision replays curation
// from the first skip, so the rows an older build skipped get applied.
// Revision 3 reads the time-windows document, which older builds skip whole.
// Revision 4 reads Moonshot's cache lifetimes, whose rows older builds skip.
// Revision 5 reads curated models with a stated zero price per unit, such as
// SearXNG's search. Older builds skip the whole row.
// Revision 6 reads the credit-billing document, which older builds skip whole.
// Revision 7 reads adaptive-thinking overrides, which older builds skip.
const CURATION_READER_REVISION: u32 = 7;

/// A digest of the rows in reader-acceptance.json that each revision was the
/// first to read, from revision 1. A loader that reads more needs a new revision
/// with its own line. Don't change a line instead: computers that already have
/// that revision would never apply the rows that they skipped under it.
#[cfg(test)]
const ACCEPTED_AT_REVISION: [&str; CURATION_READER_REVISION as usize] = [
    "68dd8cae63fda0fd266066f0617a37f5b4d0a164b270b796f046dac7f94d38a4",
    "8b5cb4666d704285fbf31f54afaf0d86882d8ab8563c46c80b3f4b811b7b3aac",
    "0a0ce16bac57a012ae715de3ff422cbff1ba1353f11bf7df9827c148762d6f0e",
    "fc3aef4c955dfddb748d205cc2bd315df1962d10a6d4cbb12b8e22e9f4a2627f",
    "423ead771c5a18582cb875c18b599db14d9a8010d923a399457274026b288848",
    "bde477bf385e8b0ae7ad67c7e2f1a330561c4546dacad2511b97b249431eed84",
    "d24d7b60f1ddbaa7d5ca848596c7c741d8ff2d73a8dd44afa9cde91dcecf6be9",
];

/// The fact-override keys this reader revision understands. When the curate
/// crate learns a key, the test below fails until the revision is bumped and
/// this list updated, so an upgraded build replays what an older one skipped.
#[cfg(test)]
const OVERRIDE_KEYS_AT_REVISION: &[&str] = &[
    "limit.context",
    "limit.output",
    "limit.audio_tokens_per_second",
    "capability.server_side_fallback",
    "capability.mid_conversation_system",
    "capability.allowed_fallback_models",
    "route.refusal_fallback.bio",
    "route.refusal_fallback.cyber",
    "capability.effort_change_cache",
    "capability.adaptive_thinking",
    "capability.preserved_reasoning",
    "capability.persistent_reasoning",
    "capability.reasoning_default",
    "capability.temperature",
    "model.status",
    "rate.output",
    "rate.input_image",
    "rate.output_image",
    "rate.cached_input_audio",
    "rate.standby.per_second",
    "rate.reasoning",
    "capability.aspect_ratios",
    "capability.output_audio",
    "limit.output_duration_ms",
    "limit.output_audio_tokens_per_second",
    "limit.output_video_tokens_per_second.resolution.360p",
    "limit.output_video_tokens_per_second.resolution.720p",
    "limit.output_video_tokens_per_second.resolution.1080p",
    "limit.output_video_tokens_per_second.resolution.4k",
];

#[derive(Clone, Default)]
pub(super) struct ReaderRules {
    /// The gaps in release numbers that the key list permits. None without one.
    pub(super) jumps: Arc<Jumps>,
    #[cfg(test)]
    pub(super) unknown_override: Option<&'static str>,
}

impl ReaderRules {
    /// The same rules with the gaps that a key list permits.
    pub(super) fn with_jumps(&self, jumps: &Arc<Jumps>) -> Self {
        let mut rules = self.clone();
        rules.jumps = Arc::clone(jumps);
        rules
    }

    pub(super) fn revision(&self) -> u32 {
        #[cfg(test)]
        if self.unknown_override.is_some() {
            return 0;
        }
        CURATION_READER_REVISION
    }

    pub(super) fn project(&self, raw: &Value) -> Result<ReceivedCuration, String> {
        #[cfg(test)]
        let knows_override = |key: &str| self.unknown_override != Some(key);
        #[cfg(not(test))]
        let knows_override = |_: &str| true;
        project_received_curation(raw, knows_override)
    }
}

pub(super) struct Verified<U = Upstream> {
    pub envelope: ReleaseEnvelope,
    pub upstream: U,
    pub curation: ReceivedCuration,
}

pub(super) trait ReplayUpstream {
    fn apply(&mut self, ops: &[ChangeOp]) -> Result<(), String>;
    fn hash(&mut self) -> Result<Hash, String>;
    fn has_model(&self, provider: &str, model: &str) -> Result<bool, String>;
    fn arriving_providers(&self) -> &Upstream;
}

impl ReplayUpstream for Upstream {
    fn apply(&mut self, ops: &[ChangeOp]) -> Result<(), String> {
        apply_ops(self, ops)
    }

    fn hash(&mut self) -> Result<Hash, String> {
        Ok(upstream_state_hash(self))
    }

    fn has_model(&self, provider: &str, model: &str) -> Result<bool, String> {
        Ok(self
            .get(provider)
            .is_some_and(|row| row.models.contains_key(model)))
    }

    fn arriving_providers(&self) -> &Upstream {
        self
    }
}

pub(super) fn verify_snapshot<U: ReplayUpstream>(
    snapshot: &mut Snapshot<Value, U>,
    keys: &ReleaseKeys,
    jumps: &Jumps,
) -> Result<(), String> {
    step(
        "snapshot envelope signature",
        verify_envelope(&snapshot.envelope, &snapshot.signatures, keys),
    )?;
    step("snapshot envelope", jumps.check_parent(&snapshot.envelope))?;
    check_state(
        &snapshot.envelope,
        || snapshot.state.upstream.hash(),
        snapshot.state.curation_set["version"].as_u64(),
        fact_hash(&snapshot.state.curation_set),
    )?;
    Ok(())
}

impl Verified {
    pub(super) fn from_snapshot(
        mut snapshot: SignedSnapshot,
        keys: &ReleaseKeys,
        rules: &ReaderRules,
    ) -> Result<Self, String> {
        verify_snapshot(&mut snapshot, keys, &rules.jumps)?;
        Ok(Self {
            envelope: snapshot.envelope,
            upstream: snapshot.state.upstream,
            curation: rules.project(&snapshot.state.curation_set)?,
        })
    }

    pub(super) fn first(
        release: SignedRelease,
        keys: &ReleaseKeys,
        rules: &ReaderRules,
    ) -> Result<Self, String> {
        Self::first_with(
            release,
            keys,
            rules,
            Upstream::new(),
            |upstream, digest, id, row| {
                digest.add_provider(&id, &row);
                upstream.insert(id, row);
                Ok(())
            },
        )
    }
}

/// Why a release can't continue a replay.
#[derive(Debug)]
pub(super) enum Refused {
    /// Its signature, its parent or one of its hashes is wrong.
    Wrong(String),
    /// Everything else, for example data that this build can't read.
    Other(String),
}

impl From<String> for Refused {
    fn from(why: String) -> Self {
        Self::Other(why)
    }
}

impl From<Refused> for String {
    fn from(refused: Refused) -> Self {
        let (Refused::Wrong(why) | Refused::Other(why)) = refused;
        why
    }
}

impl<U: ReplayUpstream> Verified<U> {
    pub(super) fn first_with(
        release: SignedRelease,
        keys: &ReleaseKeys,
        rules: &ReaderRules,
        mut upstream: U,
        mut insert: impl FnMut(&mut U, &mut UpstreamHasher, String, ProviderFacts) -> Result<(), String>,
    ) -> Result<Self, String> {
        let name = format!("verify release {}", release.envelope.release);
        step(
            &name,
            (|| -> Result<Self, String> {
                verify_change(None, &release, keys, &rules.jumps)?;
                let mut digest = UpstreamHasher::default();
                apply_genesis(release.change.upstream, |id, row| {
                    insert(&mut upstream, &mut digest, id, row)
                })?;
                let curation_set = release
                    .change
                    .curation_set
                    .ok_or("release 1 must carry its curation set")?;
                check_state(
                    &release.envelope,
                    || Ok(digest.finish()),
                    curation_set["version"].as_u64(),
                    fact_hash(&curation_set),
                )?;
                let mut curation = rules.project(&curation_set)?;
                resolve_plan_members(&mut curation, None, &upstream)?;
                Ok(Self {
                    envelope: release.envelope,
                    upstream,
                    curation,
                })
            })(),
        )
    }

    pub(super) fn advance(
        &mut self,
        release: &SignedRelease,
        keys: &ReleaseKeys,
        rules: &ReaderRules,
    ) -> Result<Option<ReceivedCuration>, Refused> {
        // The caller discards the replay on error, so there is no need to
        // clone the complete upstream just to verify the next state.
        let mut verify = || -> Result<_, Refused> {
            verify_change(Some(&self.envelope), release, keys, &rules.jumps)?;
            let raw = release.change.curation_set.as_ref();
            let previous_version = self.curation.set.version;
            let version = raw.map_or(Some(previous_version), |set| set["version"].as_u64());
            if raw.is_some() && version.is_some_and(|version| version <= previous_version) {
                return Err("curation version does not advance".to_owned().into());
            }
            let curation_hash = raw.map_or(self.envelope.curation_hash, fact_hash);
            self.upstream.apply(&release.change.upstream)?;
            check_state(
                &release.envelope,
                || self.upstream.hash(),
                version,
                curation_hash,
            )?;
            let previous_curation = raw
                .map(|raw| -> Result<_, String> {
                    let mut curation = rules.project(raw)?;
                    resolve_plan_members(&mut curation, Some(&self.curation), &self.upstream)?;
                    Ok(std::mem::replace(&mut self.curation, curation))
                })
                .transpose()?;
            self.envelope = release.envelope.clone();
            Ok(previous_curation)
        };
        let name = |why: String| format!("verify release {}: {why}", release.envelope.release);
        verify().map_err(|refused| match refused {
            Refused::Wrong(why) => Refused::Wrong(name(why)),
            Refused::Other(why) => Refused::Other(name(why)),
        })
    }
}

fn resolve_plan_members(
    curation: &mut ReceivedCuration,
    before: Option<&ReceivedCuration>,
    upstream: &impl ReplayUpstream,
) -> Result<(), String> {
    let mut error = None;
    curation.resolve_plan_members(before, |provider, model| {
        if error.is_some() {
            return false;
        }
        match upstream.has_model(provider, model) {
            Ok(known) => known,
            Err(detail) => {
                error = Some(detail);
                false
            }
        }
    });
    error.map_or(Ok(()), Err)
}

fn verify_change(
    previous: Option<&ReleaseEnvelope>,
    release: &SignedRelease,
    keys: &ReleaseKeys,
    jumps: &Jumps,
) -> Result<(), Refused> {
    let Release {
        envelope,
        change,
        signatures,
    } = release;
    verify_envelope(envelope, signatures, keys).map_err(|e| Refused::Wrong(e.to_string()))?;
    jumps
        .check_follows(envelope, previous)
        .map_err(|e| Refused::Wrong(e.to_string()))?;
    let other = |why: &str| Err(Refused::Other(why.into()));
    if change.change_hash() != envelope.change_hash {
        return Err(Refused::Wrong(
            "change_hash does not match the release's change".into(),
        ));
    }
    if change.upstream.is_empty() && change.curation_set.is_none() {
        return other("release contains no changes");
    }
    if !change
        .upstream
        .windows(2)
        .all(|pair| pair[0].key() < pair[1].key())
    {
        return other("upstream operations are not strictly sorted");
    }
    if previous
        .is_some_and(|previous| !envelope.chronology_follows(previous, !change.upstream.is_empty()))
    {
        return other("release times do not advance the verified chain");
    }
    Ok(())
}

fn check_state(
    envelope: &ReleaseEnvelope,
    upstream: impl FnOnce() -> Result<Hash, String>,
    curation_version: Option<u64>,
    curation: Hash,
) -> Result<(), Refused> {
    let wrong = |why: &str| Err(Refused::Wrong(why.into()));
    if curation_version != Some(envelope.curation_version) {
        let why = "curation version does not match envelope";
        return Err(why.to_owned().into());
    }
    let upstream = upstream()?;
    if upstream != envelope.upstream_hash {
        return wrong("upstream_hash does not match verified state");
    }
    if curation != envelope.curation_hash {
        return wrong("curation_hash does not match verified state");
    }
    if state_hash(curation, upstream) != envelope.state_hash {
        return wrong("state_hash does not match verified state");
    }
    Ok(())
}

fn empty_provider() -> ProviderFacts {
    ProviderFacts {
        provider: Default::default(),
        models: Default::default(),
    }
}

fn apply_ops(upstream: &mut Upstream, ops: &[ChangeOp]) -> Result<(), String> {
    for (provider, group) in provider_groups(ops) {
        if let Some(row) = apply_provider_ops(provider, upstream.remove(provider), group)? {
            upstream.insert(provider.to_owned(), row);
        }
    }
    Ok(())
}

pub(super) fn provider_groups(ops: &[ChangeOp]) -> impl Iterator<Item = (&str, &[ChangeOp])> {
    ops.chunk_by(|left, right| left.key().0 == right.key().0)
        .map(|group| (group[0].key().0, group))
}

pub(super) fn apply_provider_ops(
    provider: &str,
    mut row: Option<ProviderFacts>,
    group: &[ChangeOp],
) -> Result<Option<ProviderFacts>, String> {
    let had_models = row.as_ref().is_some_and(|row| !row.models.is_empty());
    let adds_model = group.iter().any(|op| matches!(op, ChangeOp::Set { .. }));
    for op in group {
        let key = op.key();
        validate_upstream_key(key)?;
        let (_, model, key) = key;
        match op {
            ChangeOp::Set {
                model, fact, value, ..
            } => {
                row.get_or_insert_with(empty_provider)
                    .models
                    .entry(model.clone())
                    .or_default()
                    .insert(fact.clone(), value.clone());
            }
            ChangeOp::SetProvider { fact, value, .. } => {
                if !had_models && !adds_model {
                    return Err(format!("set_provider names provider {provider:?} with no existing or incoming models"));
                }
                row.get_or_insert_with(empty_provider)
                    .provider
                    .insert(fact.clone(), value.clone());
            }
            ChangeOp::Remove { .. } | ChangeOp::RemoveProvider { .. } => {
                let missing = || format!("cannot remove missing upstream key {:?}", op.key());
                let row = row.as_mut().ok_or_else(missing)?;
                let facts = match model {
                    Some(model) => row.models.get_mut(model).ok_or_else(missing)?,
                    None => &mut row.provider,
                };
                facts.remove(key).ok_or_else(missing)?;
                if facts.is_empty() {
                    if let Some(model) = model {
                        row.models.remove(model);
                    }
                }
            }
        }
    }
    // A batch can remove one model and add another for the same provider.
    // Only reject an orphan if the provider still has no models afterward.
    if let Some(row) = row.as_ref().filter(|row| row.models.is_empty()) {
        if !row.provider.is_empty() {
            return Err(format!(
                "change leaves provider facts without models for {provider:?}"
            ));
        }
        return Ok(None);
    }
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_override_key_bumps_the_reader_revision() {
        let mut known: Vec<&str> = fusiform_curate::fact_overrides::OVERRIDABLE_FACTS.to_vec();
        let mut pinned = OVERRIDE_KEYS_AT_REVISION.to_vec();
        known.sort_unstable();
        pinned.sort_unstable();
        assert_eq!(
            known, pinned,
            "the override keys changed: bump CURATION_READER_REVISION and update \
             OVERRIDE_KEYS_AT_REVISION, or an upgraded build never applies entries \
             an older build skipped"
        );
        assert_eq!(
            CURATION_READER_REVISION, 7,
            "update the pinned list with the revision"
        );
    }

    /// Some curation, and the reader revision that first read all of it. Revision 1
    /// stands for everything before there was a second one. Null means that this
    /// reader still skips something in it.
    #[derive(serde::Deserialize)]
    struct Accepted {
        about: String,
        since: Option<u32>,
        curation: serde_json::Map<String, Value>,
    }

    #[test]
    fn reading_more_curation_needs_a_new_reader_revision() {
        use fusiform_curate::{attachment_limits, billing_planes, curated_models, wire_families};

        const CORPUS: &str =
            include_str!("../../../fusiform-curate/fixtures/reader-acceptance.json");
        const NEXT: u32 = CURATION_READER_REVISION + 1;
        let cases: Vec<Accepted> = serde_json::from_str(CORPUS).unwrap();
        for case in &cases {
            let mut raw = serde_json::json!({
                "version":1, "approved_at_ms":null, "approved_drafts":[], "grades":{},
                "effort_grades":{}, "kind_grades":{}, "workload_efforts":{},
                "decommissioned":{}, "vendor_facts":{},
            });
            raw.as_object_mut().unwrap().extend(case.curation.clone());
            let skipped = match ReaderRules::default().project(&raw) {
                Ok(curation) => curation.skip_report(1).map(|report| format!("{report:?}")),
                Err(error) => Some(error),
            };
            let about = &case.about;
            match (case.since, skipped) {
                (Some(since), None) => assert!(
                    since <= CURATION_READER_REVISION,
                    "{about}: read since revision {since}, but this is revision \
                     {CURATION_READER_REVISION}"
                ),
                (None, Some(_)) => {}
                (Some(_), Some(why)) => panic!("{about}: no longer read: {why}"),
                (None, None) => panic!(
                    "{about}: the reader accepts this now. Set CURATION_READER_REVISION to \
                     {NEXT} and \"since\" of this case to {NEXT}, and add its line to \
                     ACCEPTED_AT_REVISION. Without a new revision, a \
                     computer whose older build skipped such a row never applies it"
                ),
            }
        }
        for (revision, recorded) in (1..).zip(ACCEPTED_AT_REVISION) {
            let read: Vec<_> = cases
                .iter()
                .filter(|case| case.since == Some(revision))
                .map(|case| Value::Object(case.curation.clone()))
                .collect();
            assert!(
                !read.is_empty(),
                "no case shows what revision {revision} reads"
            );
            let digest = fact_hash(&Value::Array(read)).to_string();
            assert_eq!(
                digest, recorded,
                "the cases of revision {revision} changed. If the loaders read more now, leave \
                 them as they were and add a case with \"since\" {NEXT}, for a new \
                 CURATION_READER_REVISION {NEXT}"
            );
        }
        // A list can grow by a name that no case could foresee.
        let documents = fusiform_release::VendorDocument::ALL.iter();
        // Own-row facts are never read from a release, so no loader learns them.
        let facts = fusiform_protocol::SERVED_FACTS
            .iter()
            .map(|fact| fact.key)
            .filter(|key| !fusiform_protocol::OWN_ROW_FACTS.contains(key));
        let names = documents
            .map(|(_, name)| *name)
            .chain(facts.filter(|key| !key.contains('<')))
            .chain(curated_models::UNIT_BILLED_RATE_KEYS.iter().copied())
            .chain(attachment_limits::KEYS.iter().copied())
            .chain(billing_planes::AUTH_METHODS.iter().copied())
            .chain(wire_families::TOKENS.iter().copied());
        for name in names {
            assert!(
                CORPUS.contains(&format!("{name:?}")),
                "the loaders know {name:?} now. Set CURATION_READER_REVISION to {NEXT}, and add \
                 a case with it and \"since\" {NEXT}"
            );
        }
    }

    /// A release after a gap decodes and can carry a genuine signature, so
    /// only the parent check can refuse it.
    #[test]
    fn a_signed_gap_in_the_release_numbers_is_refused() {
        use fusiform_release::{sign_envelope, SigningKey};

        macro_rules! chain {
            ($name:literal) => {
                serde_json::from_slice(include_bytes!(concat!(
                    "../../../fusiform-release/fixtures/release-format-v1/chain/",
                    $name
                )))
                .unwrap()
            };
        }
        let key = SigningKey::from_bytes(&[42; 32]);
        let keys = ReleaseKeys::from([("test".to_owned(), key.verifying_key())]);
        let first: SignedRelease = chain!("release-1.json");
        let mut release: SignedRelease = chain!("release-2.json");
        let mut snapshot: SignedSnapshot = chain!("snapshot.json");
        for (number, accepted) in [(2, true), (3, false)] {
            release.envelope.release = number;
            release.signatures = sign_envelope(&release.envelope, "test", &key).unwrap();
            snapshot.envelope.release = number;
            snapshot.signatures = sign_envelope(&snapshot.envelope, "test", &key).unwrap();
            for result in [
                verify_change(Some(&first.envelope), &release, &keys, &Jumps::none())
                    .map_err(String::from),
                verify_snapshot(&mut snapshot, &keys, &Jumps::none()),
            ] {
                assert_eq!(result.is_ok(), accepted, "release {number}: {result:?}");
                if let Err(reason) = result {
                    assert!(reason.contains("across a gap"), "{reason}");
                }
            }
        }
    }

    fn apply(upstream: &mut Upstream, json: &str) -> Result<(), String> {
        apply_ops(
            upstream,
            &serde_json::from_str::<Vec<ChangeOp>>(json).unwrap(),
        )
    }

    #[test]
    fn provider_level_replay_refuses_a_set_without_models() {
        let mut upstream = Upstream::new();
        let failure = apply(
            &mut upstream,
            r#"[{"op":"set_provider","provider":"p","fact":"name","value":"P"}]"#,
        )
        .expect_err("consumer accepted a provider set without existing or incoming models");
        assert!(
            failure.contains("no existing or incoming models"),
            "{failure}"
        );
    }

    #[test]
    fn provider_level_replay_refuses_facts_orphaned_by_last_model_removal() {
        let mut upstream = Upstream::new();
        apply(
            &mut upstream,
            r#"[{"op":"set_provider","provider":"p","fact":"name","value":"P"},
                {"op":"set","provider":"p","model":"m","fact":"name","value":"M"}]"#,
        )
        .unwrap();
        let failure = apply(
            &mut upstream,
            r#"[{"op":"remove","provider":"p","model":"m","fact":"name"}]"#,
        )
        .expect_err("consumer retained the provider's facts after removing its last model");
        assert!(
            failure.contains("leaves provider facts without models"),
            "{failure}"
        );
    }

    #[test]
    fn provider_level_replay_allows_replacing_models_and_removing_the_provider() {
        let mut upstream = Upstream::new();
        apply(
            &mut upstream,
            r#"[{"op":"set_provider","provider":"p","fact":"name","value":"P"},
                {"op":"set","provider":"p","model":"m","fact":"name","value":"M"}]"#,
        )
        .unwrap();
        apply(
            &mut upstream,
            r#"[{"op":"remove","provider":"p","model":"m","fact":"name"},
                {"op":"set","provider":"p","model":"n","fact":"name","value":"N"}]"#,
        )
        .unwrap();
        assert!(!upstream["p"].provider.is_empty());
        assert_eq!(upstream["p"].models.keys().collect::<Vec<_>>(), ["n"]);
        apply(
            &mut upstream,
            r#"[{"op":"remove_provider","provider":"p","fact":"name"},
                {"op":"remove","provider":"p","model":"n","fact":"name"}]"#,
        )
        .unwrap();
        assert!(upstream.is_empty());
    }
}
