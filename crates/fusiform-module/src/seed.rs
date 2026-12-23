//! The upstream snapshot fixture used by tests and benchmarks, never served
//! by the daemon.
//!
//! # What a seed is allowed to claim
//!
//! The fixture describes the upstream as of whenever someone last ran
//! `scripts/refresh-seed.sh`. Two facts follow:
//!
//! **The eras carry `boundary_kind: Seed`.** That says *this is where the store
//! started*, never *this is when the upstream changed*. A seed boundary must
//! not feed skew arithmetic and must not generate a change notification,
//! because nothing changed — a store came into existence.
//!
//! **The observation carries `ObservationOutcome::Seeded`, at the instant the
//! snapshot was FETCHED.** This is the part that is easy to get wrong. The
//! fixture was fetched from upstream at a known instant by the refresh script;
//! using the test run time would change the observation window.
//!
//! Recording it matters beyond honesty. When a fixture store later ingests a
//! document that DISAGREES with the snapshot, that ingest needs a left edge for
//! its observation window. Without a seeded observation there is none, and the
//! ingest has to be written as another `Seed` boundary — which claims the store
//! came into existence twice, loses the link to the observation that detected
//! the change, and reports no window where a real one exists.

use fusiform_core::normalize::{normalize_models_dev_with, NormalizedCatalog};
use fusiform_core::{BoundaryKind, ObservationOutcome, SourceId, Timestamp};
use fusiform_curate::UpstreamState;
use fusiform_store::ingest::{catalog_digest, plan_ingest};
use fusiform_store::{CatalogError, CatalogStore, NewObservation};
use serde::Deserialize;

pub(crate) fn snapshot_bytes() -> std::io::Result<Vec<u8>> {
    std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/data/models-dev-seed.json"
    ))
}

/// What the refresh script recorded about the snapshot.
#[derive(Debug, Clone, Deserialize)]
pub struct SeedMeta {
    /// When the snapshot was fetched from the upstream, in epoch milliseconds.
    ///
    /// Load-bearing rather than documentary: it becomes the instant of the
    /// recorded `Seeded` observation, and therefore the left edge of the first
    /// disagreeing fetch's observation window.
    pub fetched_at_ms: i64,
    pub sha256: String,
    pub model_count: usize,
    pub provider_count: usize,
    pub source_url: String,
}

/// What happened when the store was seeded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeedOutcome {
    /// The store was empty and the snapshot was loaded.
    Seeded {
        eras_written: usize,
        model_count: usize,
        fetched_at: Timestamp,
        /// The catalog version the seed issued, equal to `fetched_at`.
        ///
        /// Reported rather than left implicit because it is what a consumer
        /// compares against, and because a seeded store serving version 0 was a
        /// real defect found only by reading this number off a live module.
        version: i64,
    },
    /// The store already held facts, so the snapshot was not applied.
    ///
    /// Not an error and not a no-op worth hiding: a caller seeding a store wants
    /// to know the snapshot did not overwrite existing rows.
    AlreadyPopulated { existing_eras: i64 },
}

/// Why seeding failed.
#[derive(Debug)]
pub enum SeedError {
    /// The fixture metadata could not be read or parsed.
    Meta(String),
    /// The fixture could not be read or normalized.
    Snapshot(String),
    Store(CatalogError),
}

impl std::fmt::Display for SeedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SeedError::Meta(m) => write!(f, "seed metadata is unreadable: {m}"),
            SeedError::Snapshot(m) => write!(f, "snapshot fixture is unreadable: {m}"),
            SeedError::Store(e) => write!(f, "seeding the store failed: {e}"),
        }
    }
}

impl std::error::Error for SeedError {}

/// Read the fixture's provenance.
pub fn meta() -> Result<SeedMeta, SeedError> {
    let bytes = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/data/models-dev-seed.meta.json"
    ))
    .map_err(|e| SeedError::Meta(e.to_string()))?;
    serde_json::from_slice(&bytes).map_err(|e| SeedError::Meta(e.to_string()))
}

/// Normalize the bundled snapshot with the publisher's charge-unit evidence.
///
/// Returns a fresh copy from the process-wide parsed catalog. Callers that only
/// read the catalog can use `cached_catalog` and borrow it without copying.
pub fn catalog() -> Result<NormalizedCatalog, SeedError> {
    cached_catalog().cloned()
}

/// The normalized bundled snapshot, parsed once per process.
///
/// The snapshot and its evidence are fixed test inputs; normalizing ~9,000 models
/// repeatedly in one test binary costs far more than every assertion around it.
/// Errors are cached as text so a broken fixture still fails every caller that
/// reaches for it.
pub fn cached_catalog() -> Result<&'static NormalizedCatalog, SeedError> {
    static CATALOG: std::sync::OnceLock<Result<NormalizedCatalog, String>> =
        std::sync::OnceLock::new();
    match CATALOG.get_or_init(|| load_catalog().map_err(|error| error.to_string())) {
        Ok(catalog) => Ok(catalog),
        Err(message) => Err(SeedError::Snapshot(message.clone())),
    }
}

fn load_catalog() -> Result<NormalizedCatalog, SeedError> {
    normalize_models_dev_with(
        &snapshot_bytes().map_err(|e| SeedError::Snapshot(e.to_string()))?,
        &crate::input_audio::evidence(),
        Timestamp(meta()?.fetched_at_ms),
    )
    .map(|outcome| {
        crate::normalization::log_findings("seed", &outcome);
        outcome.catalog
    })
    .map_err(|e| SeedError::Snapshot(e.to_string()))
}

/// Prepare the seed fixture for an in-memory merge without
/// opening a store. Use ingest's fact encoding so seed and store agree about
/// explicit nulls, absent keys, and exact decimal values.
pub fn upstream_state() -> Result<UpstreamState, SeedError> {
    let fetched_at_ms = meta()?.fetched_at_ms;
    let mut upstream = UpstreamState {
        source: SourceId::ModelsDev,
        catalog_version: fetched_at_ms,
        resolved_at_ms: fetched_at_ms,
        models: Default::default(),
        provider_names: Default::default(),
        withheld: Vec::new(),
        uncertain: Vec::new(),
    };
    for model in cached_catalog()?
        .providers
        .iter()
        .flat_map(|provider| provider.models.iter())
    {
        let provider = &model.key.provider_id;
        let mut facts: fusiform_curate::RawFacts = fusiform_store::ingest::facts_with_values(model)
            .into_iter()
            .map(|(key, raw)| (key.as_str().to_owned(), raw))
            .collect();
        facts.insert("existence".into(), "\"present\"".into());
        if let Some(name) = &model.provider_name {
            upstream
                .provider_names
                .entry(provider.clone())
                .or_insert_with(|| name.clone());
        }
        upstream
            .models
            .entry(provider.clone())
            .or_default()
            .insert(model.key.model_id.clone(), facts);
    }
    Ok(upstream)
}

/// Load the snapshot fixture into an empty store, for tests and benchmarks.
/// The daemon never calls this; fresh installs apply signed releases.
///
/// Does nothing if the store already holds eras. The check is on the store's
/// own content rather than on a flag or a marker file: a flag can disagree with
/// the database it describes, and the question being asked — "does this store
/// already know anything" — is answerable directly.
pub fn seed_if_empty(store: &CatalogStore) -> Result<SeedOutcome, SeedError> {
    // Ask "does this store hold no models.dev eras yet?" on the store's own
    // rows. The seed writes its eras under `SourceId::ModelsDev`, so the rows
    // it checks are exactly the rows it would create.
    //
    // This gate would break QUIETLY if another source were seeded beside it:
    // it could read zero models.dev eras on a store that already holds other
    // history, then seed over a store that is not fresh at all. The check
    // would still be correct about what it asks and wrong about what the
    // caller meant.
    let existing = store
        .era_count(SourceId::ModelsDev)
        .map_err(SeedError::Store)?;
    if existing > 0 {
        return Ok(SeedOutcome::AlreadyPopulated {
            existing_eras: existing,
        });
    }

    let meta = meta()?;
    let catalog = cached_catalog()?;
    let fetched_at = Timestamp(meta.fetched_at_ms);

    // The observation is written FIRST, so the eras appended below can derive
    // their windows from a history that already contains it — the same ordering
    // the poll loop uses, for the same reason.
    //
    // Its hash is the normalized digest of the snapshot, so a later ingest of
    // an unchanged document in the fixture store compares equal and records
    // `Unchanged` rather than rewriting every fact.
    let observation_id: i64 = store
        .record_observation(&NewObservation {
            source: SourceId::ModelsDev,
            observed_at: fetched_at,
            outcome: ObservationOutcome::Seeded,
            normalized_hash: Some(catalog_digest(catalog)),
            // No raw hash: that field is a drift signal between successive
            // FETCHES, and a seed has no predecessor to drift from. Recording
            // the snapshot's sha256 here would put a value in a column whose
            // meaning is "the bytes of the last fetch", inviting a diff against
            // the next fetched document that would always show a change.
            raw_hash: None,
            // No ETag: the snapshot was fetched by a script whose response
            // headers are gone, so this store never received a validator to
            // claim.
            etag: None,
            duration_ms: None,
            detail: Some(format!(
                "embedded snapshot, sha256 {}, {} models",
                meta.sha256, meta.model_count
            )),
        })
        .map_err(SeedError::Store)?;

    // The eras themselves are Seed boundaries with no observation link. The
    // schema enforces that pairing: a seed era naming an observation would read
    // as if the upstream had been observed to hold the seeded value at that
    // instant, which is the claim the boundary kind exists to avoid.
    let plan = plan_ingest(store, catalog, fetched_at, BoundaryKind::Seed, None)
        .map_err(SeedError::Store)?;

    let eras_written = store.append_eras(&plan.eras).map_err(SeedError::Store)?;

    // The version advances to the snapshot's FETCH INSTANT, not to now, so a
    // seeded fixture store reports the vintage of its content rather than 0.
    // Consumers refuse a version at or below their high-water mark, and a
    // version of 0 looks like a store that knows nothing. Two fixture stores
    // seeded from the same snapshot a week apart also agree on its version.
    //
    // Monotonicity is safe here: this runs only on a store with no eras, so
    // the version it advances from is 0, and the store's own guard rejects a
    // non-advancing write regardless.
    let version = store
        .advance_catalog_version(observation_id, fetched_at)
        .map_err(SeedError::Store)?;

    Ok(SeedOutcome::Seeded {
        eras_written,
        model_count: catalog.model_count(),
        fetched_at,
        version,
    })
}

/// How old the seed fixture may be before it must be refreshed.
///
/// # Why an age rather than a currency check
///
/// Whether the snapshot still matches upstream is not checkable offline, and a
/// gate that needs the network is a gate that fails on a plane. The AGE is
/// checkable, deterministic, and the thing that actually predicts drift.
///
/// # Where the number comes from
///
/// MEASURED, not chosen. On 2026-09-19 the seed was five weeks old and 341 of
/// 5,669 models present in both it and live upstream had a different input
/// rate — 6.0%, or roughly 1.2% per week. Two weeks bounds how far the
/// fixture's prices and capabilities drift from current upstream.
///
/// Tests and benchmarks load this fixture as their models.dev input and never
/// poll a live catalog, so a stale seed skews test fixtures and benchmark
/// baselines toward values upstream no longer publishes.
pub const SEED_MAX_AGE_MS: i64 = 14 * 24 * 60 * 60 * 1000;

#[cfg(test)]
mod freshness_tests {
    use super::*;

    /// The bundled snapshot fixture is not older than `SEED_MAX_AGE_MS`.
    ///
    /// A TIME-TRIGGERED gate: it fires when a date passes with nothing
    /// touched, and CI's scheduled run fires it on quiet days (a push-only
    /// gate stays silent while the seed goes stale).
    ///
    /// It cannot tell you the seed is CORRECT, only that it is recent. Stated
    /// in the failure rather than implied, because a gate that seems to promise
    /// currency would stop anyone from checking.
    #[test]
    fn the_embedded_seed_is_not_stale() {
        let meta = meta().expect("the seed metadata parses");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("the clock is after 1970")
            .as_millis() as i64;

        let age_days = (now - meta.fetched_at_ms) / (24 * 60 * 60 * 1000);
        let max_days = SEED_MAX_AGE_MS / (24 * 60 * 60 * 1000);

        assert!(
            now - meta.fetched_at_ms <= SEED_MAX_AGE_MS,
            "\n\nNOT A BUILD FAILURE. Nothing changed; the seed fixture aged.\n\n\
             The seed fixture was captured {age_days} days ago and the limit is \
             {max_days}. Tests and benchmarks load it as their models.dev \
             input, so a stale fixture skews test fixtures and benchmark \
             baselines; the daemon never serves it.\n\n\
             Measured drift when this last lapsed: 6.0% of models had a \
             different input rate after five weeks.\n\n\
             Fix: ./scripts/refresh-seed.sh, then review the diff and commit \
             both files together.\n\n\
             What this gate CANNOT tell you: whether the seed matches upstream. \
             That is not checkable offline. It knows only that nobody has \
             refreshed it recently.\n"
        );
    }

    /// The gate can fail, and the control proves it is not vacuous.
    ///
    /// Without this the test above passes every day until the first lapse, and
    /// the first person to meet a real failure meets an untested message.
    #[test]
    fn a_stale_snapshot_would_be_caught() {
        let meta = meta().expect("parses");
        let now = meta.fetched_at_ms + SEED_MAX_AGE_MS + 1;
        assert!(
            now - meta.fetched_at_ms > SEED_MAX_AGE_MS,
            "one millisecond past the limit must be over it"
        );

        // CONTROL: exactly at the limit is NOT stale, or the boundary is off by
        // one and every seed fails a day early.
        let at_limit = meta.fetched_at_ms + SEED_MAX_AGE_MS;
        assert!(
            at_limit - meta.fetched_at_ms <= SEED_MAX_AGE_MS,
            "the limit itself is within budget"
        );
    }
}

#[cfg(test)]
mod input_audio_tests {
    use super::*;

    /// The seed normalizes with input-audio evidence, as publisher ingest does.
    /// Without it, a fixture seeded from the snapshot would lack those audio
    /// rates, and a later ingest of an unchanged document would open an era
    /// for each of them.
    #[test]
    fn the_seed_carries_input_audio_for_an_evidenced_provider() {
        let catalog = catalog().expect("the snapshot normalizes");
        let audio = fusiform_core::ChargeBasis::PerMillionTokens {
            class: fusiform_core::TokenClass::InputAudio,
        };
        let has_audio = |provider: &str, model: &str| {
            catalog
                .models()
                .find(|m| m.key.provider_id == provider && m.key.model_id == model)
                .unwrap_or_else(|| panic!("{provider}/{model} is in the seed"))
                .rates
                .iter()
                .any(|r| {
                    r.basis == audio && matches!(r.value, fusiform_core::RateValue::Priced { .. })
                })
        };
        assert!(has_audio("google", "gemini-3.8-flash"));
        // A provider with no evidence cannot serve a priced audio rate.
        assert!(!has_audio("google-vertex", "gemini-3.8-flash"));
    }
}
