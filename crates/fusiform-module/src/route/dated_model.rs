//! Request-owned inputs for named dated reads. History and one-instant reads
//! evaluate the same inputs and then use the ordinary renderer and finishers.

use super::*;
use fusiform_protocol::ServiceTier;
use fusiform_store::serve::{HistoryRow, ModelFacts, UncertainFact, WithheldFact};

use crate::speed_twins::{self, FireworksRule, SpeedTwins, FIREWORKS_PROVIDER};

type LifetimeHistory = Vec<(i64, crate::cache_lifetimes::Rules)>;

fn load_lifetimes(
    store: &CatalogStore,
    provider: &str,
    model: &str,
) -> Result<LifetimeHistory, RouteError> {
    store
        .model_cache_lifetime_eras(provider, model)
        .map_err(|error| store_error(&error))?
        .into_iter()
        .map(|era| {
            Ok((
                era.boundary_at_ms,
                crate::cache_lifetimes::from_eras([era]).map_err(|error| store_error(&error))?,
            ))
        })
        .collect()
}

fn lifetimes_at(
    history: &[(i64, crate::cache_lifetimes::Rules)],
    at: Timestamp,
) -> Option<&crate::cache_lifetimes::Rules> {
    let index = history.partition_point(|(boundary, _)| *boundary <= at.0);
    index.checked_sub(1).map(|i| &history[i].1)
}

pub(super) struct DatedModel {
    pub(super) begins: Option<Timestamp>,
    pub(super) version: i64,
    facts: BTreeMap<FactKey, FactHistory>,
    pub(super) curated: Vec<fusiform_store::CuratedModelEra>,
    overrides: BTreeMap<(String, String), Vec<fusiform_store::FactOverrideEra>>,
    lifetimes: LifetimeHistory,
    pub(super) speed_twins: DatedSpeedTwins,
    /// Every price-window definition of this row's provider, whatever its
    /// start or model scope: a later definition that leaves this model out
    /// still ends the earlier one that covered it.
    pub(super) time_windows: Vec<fusiform_protocol::TimeWindowWire>,
    provider_known: bool,
    model_known: bool,
}

impl DatedModel {
    pub(super) fn load(
        store: &CatalogStore,
        source: SourceId,
        provider: &str,
        model: &str,
    ) -> Result<Self, RouteError> {
        let facts = store
            .model_fact_histories(source, provider, model)
            .map_err(|e| store_error(&e))?
            .into_iter()
            .map(|(key, eras)| (key, FactHistory::new(eras)))
            .collect();
        let curated = store
            .curated_model_eras(provider, model)
            .map_err(|e| store_error(&e))?;
        let mut overrides: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for era in store
            .model_fact_override_eras(provider, model)
            .map_err(|e| store_error(&e))?
        {
            overrides
                .entry((era.model_id.clone(), era.fact_key.clone()))
                .or_default()
                .push(era);
        }
        let lifetimes = load_lifetimes(store, provider, model)?;
        let current_twins = crate::curation::PublishedCuration::current_speed_twins(store)
            .map_err(RouteError::unavailable)?;
        let mut speed_twins = DatedSpeedTwins::load(store, source, &current_twins, |row| {
            row.provider_id == provider && row.base_model_id == model
        })?;
        if provider == FIREWORKS_PROVIDER && FireworksRule::base_name(model).is_some() {
            speed_twins.load_fireworks(store, source, model)?;
        }
        Ok(Self {
            begins: store
                .record_begins_at(source)
                .map_err(|e| store_error(&e))?,
            version: store.catalog_version().map_err(|e| store_error(&e))?,
            provider_known: provider_is_served(store, source, provider)?,
            model_known: store
                .model_is_known(source, provider, model)
                .map_err(|e| store_error(&e))?,
            facts,
            curated,
            overrides,
            lifetimes,
            speed_twins,
            time_windows: crate::time_windows::load(store)
                .map_err(|e| store_error(&e))?
                .into_iter()
                .filter(|era| era.provider == provider)
                .collect(),
        })
    }

    pub(super) fn raw(&self, key: &FactKey, at: Timestamp) -> Option<&str> {
        self.facts.get(key)?.raw_at(at)
    }

    pub(super) fn curated_at(&self, at: Timestamp) -> Option<&fusiform_store::NewCuratedModel> {
        self.curated_era_at(at)?.claim.as_ref()
    }

    pub(super) fn curated_era_at(&self, at: Timestamp) -> Option<&fusiform_store::CuratedModelEra> {
        let index = self
            .curated
            .partition_point(|era| era.boundary_at_ms <= at.0);
        self.curated.get(index.checked_sub(1)?)
    }

    pub(super) fn overrides_at(&self, at: Timestamp) -> crate::fact_overrides::FactOverrides {
        let latest = self.overrides.values().filter_map(|eras| {
            let index = eras.partition_point(|era| era.boundary_at_ms <= at.0);
            index.checked_sub(1).map(|i| eras[i].clone())
        });
        crate::fact_overrides::from_eras(latest)
    }

    pub(super) fn lifetimes_at(&self, at: Timestamp) -> Option<&crate::cache_lifetimes::Rules> {
        lifetimes_at(&self.lifetimes, at)
    }

    pub(super) fn read_model(
        &self,
        provider: &str,
        model: &str,
        at: Timestamp,
    ) -> (Option<ModelFacts>, Vec<WithheldFact>) {
        let mut facts = BTreeMap::new();
        let mut covering = BTreeMap::new();
        let mut found = false;
        for (key, history) in &self.facts {
            let Some(value) = self.raw(key, at) else {
                continue;
            };
            found = true;
            // Corrections can be recorded after the requested instant: their
            // closed affected interval, not their boundary, controls refusal.
            let mut covering_rows = Vec::new();
            history
                .corrections
                .visit(at.0, |row| covering_rows.push(row));
            // The disclosures list corrections in recording order, not in the
            // order in which their affected intervals started.
            covering_rows.sort_unstable();
            let corrections: Vec<_> = covering_rows
                .into_iter()
                .filter_map(|row| history.eras[row].correction.as_ref())
                .cloned()
                .collect();
            facts.insert(key.clone(), value.to_string());
            if !corrections.is_empty() {
                covering.insert((provider.into(), model.into(), key.clone()), corrections);
            }
        }
        let mut model = ModelFacts {
            provider_id: provider.into(),
            model_id: model.into(),
            facts,
        };
        let withheld = model.withhold_corrected(&covering);
        (found.then_some(model), withheld)
    }

    pub(super) fn uncertain_at(&self, model: &ModelFacts, at: Timestamp) -> Vec<UncertainFact> {
        model
            .facts
            .keys()
            .filter_map(|key| {
                let history = self.facts.get(key)?;
                let mut first = usize::MAX;
                history
                    .uncertainty
                    .visit(at.0, |row| first = first.min(row));
                let era = history.eras.get(first)?;
                Some(UncertainFact {
                    provider_id: model.provider_id.clone(),
                    model_id: model.model_id.clone(),
                    fact_key: key.clone(),
                    superseded_after: era.prior_observation_at.unwrap(),
                    superseded_by: era.boundary_at,
                })
            })
            .collect()
    }

    pub(super) fn provider_known(&self) -> bool {
        self.provider_known
    }
    pub(super) fn model_known(&self) -> bool {
        self.model_known
    }
}

pub(super) struct DatedSpeedTwins {
    twins: Vec<DatedSpeedTwin>,
    fireworks: Option<DatedFireworksBase>,
}

struct DatedFireworksBase {
    rules: Vec<(i64, Option<FireworksRule>)>,
    canonical: FactHistory,
    native: BTreeMap<String, FactHistory>,
}

struct DatedSpeedTwin {
    base: String,
    twin: String,
    mode: String,
    existence: FactHistory,
    rates: BTreeMap<String, FactHistory>,
    lifetimes: LifetimeHistory,
    fireworks: Option<(ServiceTier, FactHistory)>,
    /// The base's own prices for this level. Empty on a Fireworks pair, whose
    /// guard already holds them.
    native: Vec<FactHistory>,
    /// Whether upstream offered the base. A withdrawn row keeps its stored
    /// prices, but nobody serves them. None on a Fireworks pair.
    base_existence: Option<FactHistory>,
}

impl DatedSpeedTwins {
    /// `current` holds today's pairs: a pair identifies the serving variant,
    /// regardless of when the catalog first learned to describe it as a mode.
    pub(super) fn load(
        store: &CatalogStore,
        source: SourceId,
        current: &SpeedTwins,
        matches_base: impl Fn(&curate::speed_twins::SpeedTwin) -> bool,
    ) -> Result<Self, RouteError> {
        let mut twins = Self {
            twins: Vec::new(),
            fireworks: None,
        };
        twins.extend(store, source, current, matches_base)?;
        for twin in &mut twins.twins {
            let (provider, base) = twin
                .base
                .split_once('/')
                .expect("a twin's base names its provider");
            let mut facts = store
                .model_fact_histories(source, provider, base)
                .map_err(|error| store_error(&error))?;
            twin.base_existence = facts.remove(&FactKey::existence()).map(FactHistory::new);
            twin.native = facts
                .into_iter()
                .filter(|(key, _)| speed_twins::is_native_mode_rate(key.as_str(), &twin.mode))
                .map(|(_, eras)| FactHistory::new(eras))
                .collect();
        }
        Ok(twins)
    }

    pub(super) fn extend(
        &mut self,
        store: &CatalogStore,
        source: SourceId,
        rows: &SpeedTwins,
        matches_base: impl Fn(&speed_twins::SpeedTwin) -> bool,
    ) -> Result<(), RouteError> {
        for row in rows.values().filter(|row| matches_base(row)) {
            self.twins.extend(DatedSpeedTwin::load(
                store,
                source,
                &row.provider_id,
                &row.base_model_id,
                &row.twin_model_id,
                &row.mode,
                None,
            )?);
        }
        Ok(())
    }

    fn load_fireworks(
        &mut self,
        store: &CatalogStore,
        source: SourceId,
        base: &str,
    ) -> Result<(), RouteError> {
        let mut rules = store
            .store_document_boundaries("speed-twins")
            .map_err(|error| store_error(&error))?
            .into_iter()
            .map(|at| Ok((at, speed_twins::rule_at(store, at)?)))
            .collect::<Result<Vec<_>, RouteError>>()?;
        if let Some(first) = rules.iter().position(|(_, rule)| rule.is_some()) {
            rules.drain(..first);
        } else {
            return Ok(());
        }
        let mut base_facts = store
            .model_fact_histories(source, FIREWORKS_PROVIDER, base)
            .map_err(|error| store_error(&error))?;
        let canonical = base_facts
            .remove(&FactKey::from_stored("model.canonical_id".into()))
            .unwrap_or_default();
        let native = base_facts
            .into_iter()
            .filter(|(key, _)| key.as_str().starts_with("rate.") && key.as_str().contains(".mode."))
            .map(|(key, eras)| (key.as_str().into(), FactHistory::new(eras)))
            .collect();
        for (mode, twin) in FireworksRule::twin_ids(base) {
            if rules
                .iter()
                .any(|(_, rule)| rule.as_ref().is_some_and(|rule| rule.includes(mode)))
            {
                self.twins.extend(DatedSpeedTwin::load(
                    store,
                    source,
                    FIREWORKS_PROVIDER,
                    base,
                    &twin,
                    mode.as_str(),
                    Some(mode),
                )?);
            }
        }
        self.fireworks = Some(DatedFireworksBase {
            rules,
            canonical: FactHistory::new(canonical),
            native,
        });
        Ok(())
    }

    pub(super) fn extend_boundaries(&self, boundaries: &mut BTreeSet<i64>) {
        if let Some(base) = &self.fireworks {
            boundaries.extend(base.rules.iter().map(|(at, _)| *at));
        }
        for twin in &self.twins {
            boundaries.extend(twin.lifetimes.iter().map(|(at, _)| *at));
            for history in std::iter::once(&twin.existence)
                .chain(twin.rates.values())
                .chain(twin.fireworks.as_ref().map(|(_, canonical)| canonical))
            {
                history.extend_boundaries(boundaries);
            }
        }
    }

    pub(super) fn has_rate_at(&self, base: &str, key: &str, at: Timestamp) -> bool {
        self.twins.iter().any(|twin| {
            twin.base == base
                && twin
                    .eligible_at(at, self.fireworks.as_ref())
                    .unwrap_or(false)
                && if key.contains(".ttl.") {
                    twin.lifetime_rates(at).any(|(derived, _)| derived == key)
                } else {
                    twin.rates
                        .get(key)
                        .and_then(|rate| dated_rate(rate, at))
                        .is_some()
                }
        })
    }

    pub(super) fn apply(&self, at: Timestamp, response: &mut CatalogGetResponse) {
        for twin in &self.twins {
            let Some(facts) = response.models.get_mut(&twin.base) else {
                continue;
            };
            match twin.eligible_at(at, self.fireworks.as_ref()) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(notice) => {
                    speed_twins::report(&notice);
                    continue;
                }
            }
            let rates = twin
                .rates
                .iter()
                .filter_map(|(key, rate)| Some((key.clone(), dated_rate(rate, at)?)));
            let lifetimes = curate::cache_lifetimes::has_standard_write_prices(facts)
                .then(|| twin.lifetime_rates(at))
                .into_iter()
                .flatten();
            for (key, value) in rates.chain(lifetimes) {
                if response
                    .withheld
                    .iter()
                    .any(|w| w.model == twin.base && w.fact_key == key)
                {
                    continue;
                }
                facts.insert(key, value);
            }
        }
    }
}

impl DatedSpeedTwin {
    fn load(
        store: &CatalogStore,
        source: SourceId,
        provider: &str,
        base: &str,
        twin: &str,
        mode: &str,
        fireworks: Option<ServiceTier>,
    ) -> Result<Option<Self>, RouteError> {
        let mut facts = store
            .model_fact_histories(source, provider, twin)
            .map_err(|error| store_error(&error))?;
        let Some(existence) = facts.remove(&FactKey::existence()) else {
            return Ok(None);
        };
        let fireworks = fireworks.map(|mode| {
            let canonical = facts
                .remove(&FactKey::from_stored("model.canonical_id".into()))
                .unwrap_or_default();
            (mode, FactHistory::new(canonical))
        });
        let rates = facts
            .into_iter()
            .filter_map(|(key, eras)| {
                speed_twins::mode_rate_key(key.as_str(), mode)
                    .map(|key| (key, FactHistory::new(eras)))
            })
            .collect();
        Ok(Some(Self {
            base: format!("{provider}/{base}"),
            twin: twin.into(),
            mode: mode.into(),
            existence: FactHistory::new(existence),
            rates,
            lifetimes: load_lifetimes(store, provider, twin)?,
            fireworks,
            native: Vec::new(),
            base_existence: None,
        }))
    }

    fn lifetime_rates(
        &self,
        at: Timestamp,
    ) -> impl Iterator<Item = (String, serde_json::Value)> + '_ {
        lifetimes_at(&self.lifetimes, at)
            .filter(|rules| !rules.is_empty())
            .into_iter()
            .flat_map(move |rules| {
                let (provider, _) = self.base.split_once('/').expect("a twin has a provider");
                let mode_suffix = format!(".mode.{}", self.mode);
                // Replay the twin's own standard prices, including unpriced
                // entries that cause the lifetime rule's guard to fail.
                let mut card = self
                    .rates
                    .iter()
                    .filter_map(|(key, history)| {
                        let key = key.strip_suffix(&mode_suffix)?;
                        let mut value = fact_for_the_wire(history.readable_at(at)?);
                        name_the_provenance_of_a_pre_0_11_row(&mut value);
                        Some((key.to_owned(), value))
                    })
                    .collect();
                curate::cache_lifetimes::apply(rules, provider, &self.twin, &mut card);
                card.into_iter().filter_map(|(key, value)| {
                    if !key.contains(".ttl.") {
                        return None;
                    }
                    speed_twins::mode_rate_key(&key, &self.mode).map(|key| (key, value))
                })
            })
    }

    fn eligible_at(
        &self,
        at: Timestamp,
        guard: Option<&DatedFireworksBase>,
    ) -> Result<bool, String> {
        let present = |existence: &FactHistory| existence.readable_at(at) == Some("\"present\"");
        if !present(&self.existence) {
            return Ok(false);
        }
        let twin = &self.twin;
        let native_level = || speed_twins::native_level_notice(&self.base, &self.mode, twin);
        let Some((mode, canonical)) = &self.fireworks else {
            let base_present = self.base_existence.as_ref().is_some_and(present);
            return if base_present && self.native.iter().any(|rate| rate.publishes_at(at)) {
                Err(native_level())
            } else {
                Ok(true)
            };
        };
        let guard = guard.expect("a dated Fireworks twin has its base's history");
        let index = guard.rules.partition_point(|(start, _)| *start <= at.0);
        if !index
            .checked_sub(1)
            .and_then(|i| guard.rules[i].1.as_ref())
            .is_some_and(|rule| rule.includes(*mode))
        {
            return Ok(false);
        }
        let base_id = guard
            .canonical
            .readable_at(at)
            .and_then(speed_twins::canonical_id);
        if base_id.is_none()
            || base_id
                != canonical
                    .readable_at(at)
                    .and_then(speed_twins::canonical_id)
        {
            return Err(format!(
                "{FIREWORKS_PROVIDER}/{twin}: {} has no matching model.canonical_id",
                self.base
            ));
        }
        if guard.native.iter().any(|(key, history)| {
            speed_twins::is_native_mode_rate(key, mode.as_str()) && history.publishes_at(at)
        }) {
            return Err(native_level());
        }
        Ok(true)
    }
}

fn dated_rate(rate: &FactHistory, at: Timestamp) -> Option<serde_json::Value> {
    let mut value = fact_for_the_wire(rate.readable_at(at)?);
    // Ingest writes missing_rate as the tombstone when a published rate
    // disappears. The mode key advertises only rates held by the twin.
    if speed_twins::is_missing_rate(&value) {
        return None;
    }
    name_the_provenance_of_a_pre_0_11_row(&mut value);
    Some(value)
}

struct FactHistory {
    eras: Vec<HistoryRow>,
    corrections: IntervalIndex,
    uncertainty: IntervalIndex,
}

impl FactHistory {
    fn extend_boundaries(&self, boundaries: &mut BTreeSet<i64>) {
        for era in &self.eras {
            boundaries.insert(era.boundary_at.0);
            if let Some(correction) = &era.correction {
                boundaries.insert(correction.affected_from.0);
                boundaries.extend(correction.affected_until.0.checked_add(1));
            }
        }
    }

    fn raw_at(&self, at: Timestamp) -> Option<&str> {
        let index = self.eras.partition_point(|era| era.boundary_at <= at);
        index
            .checked_sub(1)
            .map(|index| self.eras[index].value_json.as_str())
    }

    /// Whether the row prices this rate, even if a correction withholds it.
    fn publishes_at(&self, at: Timestamp) -> bool {
        self.raw_at(at)
            .is_some_and(|raw| !speed_twins::is_missing_rate(&fact_for_the_wire(raw)))
    }

    fn readable_at(&self, at: Timestamp) -> Option<&str> {
        let raw = self.raw_at(at)?;
        let mut withheld = false;
        self.corrections.visit(at.0, |_| withheld = true);
        (!withheld).then_some(raw)
    }

    fn new(eras: Vec<HistoryRow>) -> Self {
        let mut corrections = Vec::new();
        let mut uncertainty = Vec::new();
        for (row, era) in eras.iter().enumerate() {
            if let Some(c) = &era.correction {
                corrections.push(Interval::new(c.affected_from.0, c.affected_until.0, row));
            }
            if let Some(prior) = era.prior_observation_at {
                // Observation uncertainty excludes both endpoints.
                if let (Some(from), Some(until)) =
                    (prior.0.checked_add(1), era.boundary_at.0.checked_sub(1))
                {
                    if from <= until {
                        uncertainty.push(Interval::new(from, until, row));
                    }
                }
            }
        }
        Self {
            eras,
            corrections: IntervalIndex::new(corrections),
            uncertainty: IntervalIndex::new(uncertainty),
        }
    }
}

struct Interval {
    from: i64,
    until: i64,
    row: usize,
    subtree_until: i64,
}

impl Interval {
    fn new(from: i64, until: i64, row: usize) -> Self {
        Self {
            from,
            until,
            row,
            subtree_until: until,
        }
    }
}

/// A balanced interval tree stored in start-time order. The midpoint of each
/// slice is its root and records the largest end in that subtree, so a read can
/// skip intervals that ended before the requested instant.
struct IntervalIndex(Vec<Interval>);

impl IntervalIndex {
    fn new(mut intervals: Vec<Interval>) -> Self {
        intervals.sort_unstable_by_key(|interval| interval.from);
        fn build(entries: &mut [Interval]) -> i64 {
            let (left, right) = entries.split_at_mut(entries.len() / 2);
            let Some((root, right)) = right.split_first_mut() else {
                return i64::MIN;
            };
            root.subtree_until = root.until.max(build(left)).max(build(right));
            root.subtree_until
        }
        build(&mut intervals);
        Self(intervals)
    }

    fn visit(&self, at: i64, mut visit_row: impl FnMut(usize)) {
        fn walk(entries: &[Interval], at: i64, visit_row: &mut impl FnMut(usize)) {
            let (left, right) = entries.split_at(entries.len() / 2);
            let Some((root, right)) = right.split_first() else {
                return;
            };
            if root.subtree_until < at {
                return;
            }
            walk(left, at, visit_row);
            if root.from <= at {
                if at <= root.until {
                    visit_row(root.row);
                }
                walk(right, at, visit_row);
            }
        }
        walk(&self.0, at, &mut visit_row);
    }
}
