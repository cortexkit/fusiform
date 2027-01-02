use std::collections::{BTreeMap, BTreeSet};

use crate::{
    apply_effort_facts,
    billing_planes::{self, Plane, PlaneKind, RuleState},
    cache_lifetimes, fact_for_the_wire, is_effort_fact, is_mode_rate,
    name_the_provenance_of_a_pre_0_11_row, narrow_to_requested,
    speed_twins::{FireworksVariants, SpeedTwin, SpeedTwins, FIREWORKS_PROVIDER, VARIANT_OF},
    stamp_rate_provenance, CurationSet, Facts, RawFacts, RecordedEffortGrade,
    RecordedWorkloadEffort, ServedState, RATE,
};
use fusiform_protocol::{BillingRuleWire, CatalogGetResponse, PlaneWire};

#[derive(Clone, Default)]
pub struct Quality {
    pub grades: Vec<RecordedGrade>,
    pub efforts: Vec<RecordedEffortGrade>,
    pub workloads: Vec<RecordedWorkloadEffort>,
    /// The currently decommissioned model keys and the marks' recording times.
    pub marks: BTreeMap<String, i64>,
}

#[derive(Clone)]
pub struct RecordedGrade {
    pub model: String,
    pub kind: Option<String>,
    pub grade: Grade,
    pub graded_effort: Option<String>,
    pub recorded_at_ms: i64,
}

#[derive(Clone)]
pub enum Grade {
    Chat {
        elo: serde_json::Number,
        eq: serde_json::Number,
    },
    NonChat {
        grade: serde_json::Number,
    },
}

/// Add the facts shared by the plain and billing-plane views. A dated read
/// supplies only the lifetime rules in force at the requested instant.
pub fn derive_row_facts(
    response: &mut ServedState,
    current: Option<&CurationSet<'_>>,
    lifetimes: &cache_lifetimes::Rules,
    quality: &Quality,
    requested_prefixes: Option<&Vec<String>>,
) {
    for (identity, facts) in &mut response.models {
        if let Some((provider, model)) = identity.split_once('/') {
            crate::cache_lifetimes::apply(lifetimes, provider, model, facts);
        }
    }
    if let Some(current) = current {
        for (identity, facts) in &mut response.models {
            if let Some((provider, model)) = identity.split_once('/') {
                // Google's GenerateContent temperature range and generic audio
                // conversion are not verified for these Live Interactions rows.
                let curated_live_interactions =
                    matches!(
                        identity.as_str(),
                        "google/gemini-live-1" | "google/gemini-live-duplex-1"
                    ) && response.curated.iter().any(|row| row.model == *identity);
                // Attachment limits are rules of the endpoint that receives the
                // request, not of the model. An alias routes through another
                // backend (Code Assist for the Antigravity rows), whose limits no
                // source states, so it gets none rather than its target's.
                let alias = response
                    .aliased
                    .iter()
                    .find(|alias| alias.model == *identity);
                if alias.is_none() {
                    crate::attachment_limits::apply(
                        current.attachment_limits,
                        provider,
                        model,
                        facts,
                    );
                    if !curated_live_interactions {
                        crate::temperature_ranges::apply(
                            current.temperature_ranges,
                            provider,
                            facts,
                        );
                    }
                }
                // A curated model can state a more specific conversion than
                // the provider default; keep that sourced claim intact.
                if !curated_live_interactions
                    && facts.contains_key("rate.input_audio")
                    && !facts.contains_key("limit.audio_tokens_per_second")
                {
                    // An alias borrows the target's conversion as well as its audio rate.
                    let (audio_provider, audio_model) = alias
                        .map(|alias| {
                            (
                                alias.target_provider_id.as_str(),
                                alias.target_model_id.as_str(),
                            )
                        })
                        .unwrap_or((provider, model));
                    if let Some(audio) = current
                        .input_audio
                        .get(audio_provider)
                        .and_then(|row| row.audio_tokens_per_second.as_ref())
                    {
                        facts.insert(
                            "limit.audio_tokens_per_second".to_string(),
                            serde_json::json!(audio.value_for(audio_model)),
                        );
                    }
                }
            }
        }
        apply_model_lineage(current.model_lineage, response);
    }
    apply_quality_scores(quality, response, requested_prefixes);
    apply_effort_facts(quality, response, requested_prefixes);
}

/// Get the exact upstream card a declared quota proxy may borrow for this row.
pub fn plane_rate_target<'a>(
    speed_twins: &'a SpeedTwins,
    identity: &str,
    facts: &'a Facts,
    provider: &str,
) -> Option<&'a str> {
    let api_card = identity.split_once('/').and_then(|(p, m)| {
        speed_twins
            .values()
            .find(|row| row.provider_id == p && row.twin_model_id == m)
            .map(|row| row.api_card.as_str())
    });
    api_card
        .or_else(|| facts.get("model.canonical_id").and_then(|v| v.as_str()))
        .and_then(|id| id.split_once('/'))
        .filter(|(p, id)| *p == provider && !id.is_empty())
        .map(|(_, id)| id)
}

pub struct PlaneRateCard {
    pub facts: RawFacts,
    /// The donor's sourced fallback, only if the stored reasoning key was absent.
    pub reasoning_override: Option<fusiform_protocol::FactOverrideWire>,
}

/// Project a billing plane from upstream cards already read at the same
/// instant. Each card is keyed by its model id under the rate provider.
pub fn project_plane(
    response: &mut ServedState,
    wire: PlaneWire,
    declared: Option<&Plane>,
    speed_twins: &SpeedTwins,
    cards: &BTreeMap<String, PlaneRateCard>,
) {
    if wire.auth_method == "gateway" {
        // Endpoint corrections describe the upstream API address, which the
        // gateway view omits in favor of the credential's own endpoint.
        response.wire_corrections.clear();
    }
    response.plane = Some(wire);
    let added_reasoning: BTreeSet<_> = response
        .fact_overrides
        .iter()
        .filter(|row| row.fact_key == "rate.reasoning")
        .map(|row| row.model.as_str())
        .collect();
    let mut replaced_reasoning = BTreeSet::new();
    let mut borrowed_reasoning = Vec::new();
    for (identity, facts) in &mut response.models {
        if let Some(declared) = declared {
            let mut borrowed_override = None;
            if let Some(provider) = declared.borrows_rates_from() {
                let origin = plane_rate_target(speed_twins, identity, facts, provider)
                    .and_then(|id| cards.get_key_value(id));
                borrow_plane_rates(
                    facts,
                    provider,
                    origin.map(|(id, card)| (id.as_str(), &card.facts)),
                );
                replaced_reasoning.insert(identity);
                if let Some(mut row) = origin
                    .filter(|_| {
                        facts
                            .get("capability.reasoning")
                            .and_then(serde_json::Value::as_bool)
                            == Some(true)
                    })
                    .and_then(|(_, card)| card.reasoning_override.clone())
                {
                    // Keep the claim's original provider, but disclose it on
                    // the plan row whose borrowed output price resolves it.
                    row.model.clone_from(identity);
                    facts.insert(row.fact_key.clone(), row.value.clone());
                    borrowed_override = Some(row);
                }
            }
            let reasoning_was_added = added_reasoning.contains(identity.as_str());
            let rules = apply_billing_plane(identity, facts, declared, reasoning_was_added);
            if rules.iter().any(|rule| rule.fact_key == "rate.reasoning") {
                if reasoning_was_added {
                    replaced_reasoning.insert(identity);
                }
            } else {
                borrowed_reasoning.extend(borrowed_override);
            }
            response.billing_rules.extend(rules);
            if !response.wire_corrections.iter().any(|correction| {
                correction.withheld
                    && format!("{}/{}", correction.provider, correction.model) == *identity
            }) {
                let announced = crate::curated_models::is_announced(facts)
                    && response.curated.iter().any(|row| &row.model == identity);
                // The plane's sources verify its protocol for plain requests.
                if let Some(family) = declared.wire_family.as_ref().filter(|family| {
                    !announced
                        && !crate::render::speaks_only_a_live_protocol(facts)
                        && !crate::render::needs_its_own_protocol(facts, family)
                }) {
                    facts.insert("wire.family".to_string(), serde_json::json!(family));
                }
            }
        }
    }
    // A plane can set the same value as the addition. Attribute that value
    // to the plane alone, rather than relying on a value comparison later.
    response
        .fact_overrides
        .retain(|row| row.fact_key != "rate.reasoning" || !replaced_reasoning.contains(&row.model));
    response.fact_overrides.extend(borrowed_reasoning);
    if declared.is_some_and(marks_its_own_rates) {
        for row in &mut response.fact_overrides {
            if let Some(served) = response
                .models
                .get(&row.model)
                .and_then(|facts| facts.get(&row.fact_key))
            {
                crate::project::follow_rate_marker(row, served);
            }
        }
    }
}

/// Narrow only after the plane and speed modes have used the supporting facts.
/// Window rates are derived here, from the final base rates and the window
/// definitions in force at the read instant, before the filter drops bases.
pub fn finish_view(
    response: &mut ServedState,
    speed_twins: Option<&SpeedTwins>,
    time_windows: &[fusiform_protocol::TimeWindowWire],
    requested_prefixes: Option<&Vec<String>>,
) {
    crate::time_windows::apply(time_windows, response);
    for facts in response.models.values_mut() {
        narrow_to_requested(facts, requested_prefixes);
    }
    if let Some(rows) = speed_twins {
        retain_speed_twins(rows, response);
    }
    response.billing_rules.retain(|rule| {
        response
            .models
            .get(&rule.model)
            .is_some_and(|facts| facts.contains_key(&rule.fact_key))
    });
    response.canonical_links.retain(|link| {
        response
            .models
            .get(&link.model)
            .is_some_and(|facts| facts.contains_key("model.canonical_id"))
    });
    retain_served_overrides(response);
    retain_quality_disclosure(response);
    retain_requested_wire_corrections(response, requested_prefixes);
    // The filter can drop every window rate a definition explains.
    crate::time_windows::retain_time_windows(response);
}

pub fn annotate_speed_twin(row: &SpeedTwin, response: &mut ServedState) {
    let twin = format!("{}/{}", row.provider_id, row.twin_model_id);
    if let Some(facts) = response.models.get_mut(&twin) {
        facts.entry("model.mode_of".into()).or_insert_with(|| {
            serde_json::json!({
                "model_id": row.base_model_id, "mode": row.mode,
            })
        });
    }
}

pub fn annotate_fireworks_variants(variants: &FireworksVariants, response: &mut ServedState) {
    for (model, variant) in variants {
        if let Some(facts) = response
            .models
            .get_mut(&format!("{FIREWORKS_PROVIDER}/{model}"))
        {
            if !facts.contains_key("model.mode_of") {
                facts.insert(
                    VARIANT_OF.into(),
                    serde_json::to_value(variant).expect("Fireworks variant serializes"),
                );
            }
        }
    }
}

/// Join a twin's rates only after billing projection, so a base-mode call and
/// a call to the twin id use the same rate.
pub fn apply_speed_twin(
    row: &SpeedTwin,
    base: &str,
    card: Facts,
    reasoning_was_added: bool,
    response: &mut ServedState,
) {
    let Some(facts) = response.models.get_mut(base) else {
        return;
    };
    let keeps_lifetime_prices = cache_lifetimes::has_standard_write_prices(facts)
        && response
            .plane
            .as_ref()
            .is_none_or(|plane| plane.kind != PlaneKind::QuotaProxy.as_str());
    for (key, value) in card {
        // The base reasoning addition already follows the selected output
        // mode. Only a distinct price or plane rule needs a reasoning mode key.
        if reasoning_was_added && key == "rate.reasoning" {
            continue;
        }
        if key.contains(".ttl.") && !keeps_lifetime_prices {
            continue;
        }
        if let Some(key) = crate::speed_twins::mode_rate_key(&key, &row.mode) {
            facts.insert(key, value);
        }
    }
    for (key, value) in [
        ("route.mode_wire_ids", &row.twin_model_id),
        ("route.mode_labels", &row.label),
    ] {
        facts
            .entry(key.into())
            .or_insert_with(|| serde_json::json!({}))
            .as_object_mut()
            .expect("speed route fact is an object")
            .insert(row.mode.clone(), serde_json::json!(value));
    }
}

pub fn has_reasoning_override(response: &ServedState, identity: &str) -> bool {
    response
        .fact_overrides
        .iter()
        .any(|row| row.model == identity && row.fact_key == "rate.reasoning")
}

fn retain_speed_twins(rows: &SpeedTwins, response: &mut CatalogGetResponse) {
    response.speed_twins = rows
        .values()
        .filter_map(|row| {
            let model = format!("{}/{}", row.provider_id, row.base_model_id);
            let twin = format!("{}/{}", row.provider_id, row.twin_model_id);
            let base_served = response.models.get(&model).is_some_and(|facts| {
                facts.contains_key("route.mode_wire_ids")
                    || facts.contains_key("route.mode_labels")
                    || facts
                        .keys()
                        .any(|key| crate::speed_twins::is_native_mode_rate(key, &row.mode))
            });
            let twin_served = response.models.get(&twin).is_some_and(|facts| {
                facts
                    .get("model.mode_of")
                    .is_some_and(|of| of["model_id"] == row.base_model_id && of["mode"] == row.mode)
            });
            (base_served || twin_served).then(|| fusiform_protocol::SpeedTwinWire {
                model,
                twin,
                mode: fusiform_protocol::ServiceTier::from_name(&row.mode)
                    .expect("speed twin levels are validated when loaded"),
                label: row.label.clone(),
                source_ref: row.source_ref.clone(),
                review_by_ms: row.review_by_ms,
            })
        })
        .collect();
}

fn retain_requested_wire_corrections(
    response: &mut CatalogGetResponse,
    prefixes: Option<&Vec<String>>,
) {
    // A wire.family read also fetches wire.api to discover whether the
    // endpoint is withheld. Disclose endpoint corrections only if the caller
    // requested wire.api itself.
    if prefixes.is_some_and(|prefixes| !prefixes.iter().any(|p| "wire.api".starts_with(p))) {
        response.wire_corrections.clear();
    } else {
        // Pages group disclosures by provider. Match that order on full reads
        // without changing the order of disclosures within a provider.
        response
            .wire_corrections
            .sort_by(|left, right| left.provider.cmp(&right.provider));
    }
}

fn apply_model_lineage(
    classifications: &crate::model_lineage::ModelLineage,
    response: &mut CatalogGetResponse,
) {
    for (identity, facts) in &mut response.models {
        let lineage = classifications.lookup(
            identity,
            facts
                .get("model.family")
                .and_then(serde_json::Value::as_str),
            facts
                .get("model.canonical_id")
                .and_then(serde_json::Value::as_str),
            response
                .aliased
                .iter()
                .any(|alias| &alias.model == identity),
        );
        if let Some(lineage) = lineage {
            facts.insert("model.lineage".into(), serde_json::json!(lineage));
        }
    }
}

/// The row fact required to apply a task grade, independent of its lookup key.
pub enum TaskGradeRequirement {
    Contains(&'static str, &'static str),
    Equals(&'static str, &'static str),
}

impl TaskGradeRequirement {
    const BY_GRADE_FACT: [(&str, Self); 6] = [
        (
            "quality.grade.transcription",
            Self::Contains("capability.input_modalities", "audio"),
        ),
        (
            "quality.grade.speech",
            Self::Contains("capability.output_modalities", "audio"),
        ),
        (
            "quality.grade.image",
            Self::Contains("capability.output_modalities", "image"),
        ),
        (
            "quality.grade.video",
            Self::Contains("capability.output_modalities", "video"),
        ),
        ("quality.grade.search", Self::Equals("model.type", "search")),
        (
            "quality.grade.decision",
            Self::Equals("model.kind", "decision"),
        ),
    ];

    pub fn for_kind(kind: &str) -> Option<Self> {
        Self::BY_GRADE_FACT.into_iter().find_map(|(key, rule)| {
            (key.strip_prefix("quality.grade.") == Some(kind)).then_some(rule)
        })
    }

    pub fn required_facts_for_prefixes(
        prefixes: &[String],
    ) -> impl Iterator<Item = &'static str> + '_ {
        Self::BY_GRADE_FACT
            .into_iter()
            .filter(move |(key, _)| prefixes.iter().any(|prefix| key.starts_with(prefix)))
            .map(|(_, rule)| match rule {
                Self::Contains(fact, _) | Self::Equals(fact, _) => fact,
            })
    }

    pub fn matches_row(&self, facts: &Facts) -> bool {
        match *self {
            Self::Contains(fact, required) => facts
                .get(fact)
                .and_then(serde_json::Value::as_array)
                .is_some_and(|values| values.iter().any(|v| v.as_str() == Some(required))),
            Self::Equals(fact, required) => {
                facts.get(fact).and_then(serde_json::Value::as_str) == Some(required)
            }
        }
    }
}

/// ELO and EQ, at the usual effort or another, describe chat work only. A row
/// without a type label can still be a chat model.
pub fn takes_chat_scores(facts: &Facts) -> bool {
    facts
        .get("model.type")
        .and_then(serde_json::Value::as_str)
        .is_none_or(|kind| kind == "chat")
}

/// A private row takes grades from its maker, but a mark belongs to the
/// actual row being routed, not the maker it is linked to.
pub fn apply_own_quality_scores(
    quality: &Quality,
    response: &mut CatalogGetResponse,
    requested_prefixes: Option<&Vec<String>>,
) {
    apply_scores(quality, response, requested_prefixes, true);
}

fn apply_quality_scores(
    quality: &Quality,
    response: &mut CatalogGetResponse,
    requested_prefixes: Option<&Vec<String>>,
) {
    apply_scores(quality, response, requested_prefixes, false);
}

fn apply_scores(
    quality: &Quality,
    response: &mut CatalogGetResponse,
    requested_prefixes: Option<&Vec<String>>,
    own: bool,
) {
    let requested = |key: &str| {
        requested_prefixes.is_none_or(|prefixes| prefixes.iter().any(|p| key.starts_with(p)))
    };
    let scores = quality
        .grades
        .iter()
        .fold(BTreeMap::<&str, Vec<_>>::new(), |mut scores, row| {
            if !row.model.starts_with("local:") {
                scores.entry(&row.model).or_default().push(row);
            }
            scores
        });
    let mut newest = None;
    for (identity, facts) in &mut response.models {
        let canonical = facts
            .get("model.canonical_id")
            .and_then(serde_json::Value::as_str);
        // An alias without a served canonical identity has no independent grade.
        if canonical.is_none()
            && response
                .aliased
                .iter()
                .any(|alias| &alias.model == identity)
        {
            continue;
        }
        let graded = canonical.unwrap_or(identity).to_owned();
        let marked = if own { identity } else { &graded };
        if let Some(&marked_at_ms) = quality
            .marks
            .get(marked)
            .filter(|_| requested("quality.decommissioned"))
        {
            facts.insert(
                "quality.decommissioned".into(),
                serde_json::Value::Bool(true),
            );
            newest = Some(newest.map_or(marked_at_ms, |n: i64| n.max(marked_at_ms)));
        }
        let Some(rows) = scores.get(graded.as_str()) else {
            continue;
        };
        for row in rows {
            let grade = &row.grade;
            let values = match grade {
                Grade::Chat { elo, eq } if takes_chat_scores(facts) => {
                    vec![
                        ("quality.elo".to_string(), elo),
                        ("quality.eq".to_string(), eq),
                    ]
                }
                Grade::NonChat { grade } => {
                    let Some(kind) = &row.kind else { continue };
                    if !TaskGradeRequirement::for_kind(kind)
                        .is_some_and(|requirement| requirement.matches_row(facts))
                    {
                        continue;
                    }
                    vec![(format!("quality.grade.{kind}"), grade)]
                }
                _ => continue,
            };
            for (key, value) in values {
                if !requested(&key) {
                    continue;
                }
                facts.insert(key, serde_json::Value::Number(value.clone()));
                newest =
                    Some(newest.map_or(row.recorded_at_ms, |n: i64| n.max(row.recorded_at_ms)));
            }
        }
    }
    response.quality_scores = newest.map(|graded_at_ms| fusiform_protocol::QualityScoresWire {
        graded_by: "operator".to_string(),
        graded_at_ms,
    });
    retain_quality_disclosure(response);
}

pub fn counts_for_quality_disclosure(facts: &Facts) -> bool {
    facts.contains_key("quality.elo")
        || facts.contains_key("quality.eq")
        || facts.keys().any(|key| key.starts_with("quality.grade."))
        || facts.contains_key("quality.decommissioned")
        || facts.keys().any(|key| is_effort_fact(key))
}

pub fn retain_quality_disclosure(response: &mut CatalogGetResponse) {
    if !response.models.values().any(counts_for_quality_disclosure) {
        response.quality_scores = None;
    }
}

/// Keep only override disclosures whose value `models` still serves under the
/// disclosed identity.
///
/// Steps after rendering can remove or replace an overridden fact: the plane
/// view's final fact filter, or a curated row standing in for a withdrawn
/// upstream row. A disclosure left behind would claim a value the response
/// does not carry.
fn retain_served_overrides(response: &mut CatalogGetResponse) {
    let models = &response.models;
    response.fact_overrides.retain(|row| {
        models
            .get(&row.model)
            .and_then(|facts| facts.get(&row.fact_key))
            == Some(&row.value)
    });
}

fn borrow_plane_rates(facts: &mut Facts, provider: &str, origin: Option<(&str, &RawFacts)>) {
    if let Some((model_id, origin)) = origin {
        // InheritedFrom requires a family string. Use an empty one when the
        // family is absent or null: the canonical id identifies this API row.
        let family = origin
            .get("model.family")
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default();
        let marker = serde_json::to_value(fusiform_protocol::money::InheritedFrom {
            provider_id: provider.to_string(),
            model_id: Some(model_id.to_string()),
            mapping: None,
            family,
            basis: "quota_proxy".to_string(),
        })
        .expect("a struct of strings serialises");
        facts.retain(|key, _| !key.starts_with(RATE));
        for (key, raw) in origin {
            if !key.starts_with(RATE) {
                continue;
            }
            let mut value = fact_for_the_wire(raw);
            name_the_provenance_of_a_pre_0_11_row(&mut value);
            if let Some(obj) = value.as_object_mut() {
                obj.insert("inherited_from".into(), marker.clone());
            }
            facts.insert(key.clone(), value);
        }
    } else {
        let unpriced = serde_json::to_value(fusiform_protocol::RateValue::Unpriced {
            reason: fusiform_protocol::UnpricedReason::NoApiCard,
            inherited_from: None,
        })
        .expect("a rate value serialises");
        for (key, value) in facts.iter_mut() {
            if key.starts_with(RATE) {
                *value = unpriced.clone();
            }
        }
        // A plan can omit rate facts entirely. Still give callers an explicit
        // reason for the unavailable base quota weights rather than silence.
        for class in ["input", "output", "cache_read", "cache_write", "reasoning"] {
            facts.insert(format!("rate.{class}"), unpriced.clone());
        }
    }
}

/// Whether the plane serves its provider's own list prices as quota weights.
fn marks_its_own_rates(plane: &Plane) -> bool {
    plane.kind == PlaneKind::QuotaProxy && plane.borrows_rates_from().is_none()
}

fn apply_billing_plane(
    identity: &str,
    facts: &mut BTreeMap<String, serde_json::Value>,
    plane: &Plane,
    reasoning_was_added: bool,
) -> Vec<BillingRuleWire> {
    if plane.auth_method == "gateway" {
        // A gateway's address belongs to the credential. Keeping the upstream
        // endpoint here could send the gateway credential to the wrong host.
        facts.remove("wire.api");
    }
    if plane.provider_id == "openai" && plane.auth_method == "chatgpt" {
        // ChatGPT bills cache writes as input and accepts no cache lifetime.
        facts.retain(|key, _| {
            key != "capability.cache_lifetimes" && !(key.starts_with(RATE) && key.contains(".ttl."))
        });
    }
    if plane.kind == PlaneKind::QuotaProxy {
        // A subscription may not offer an API service mode. Keeping its price
        // would claim a charge for a mode whose availability is not established.
        facts.retain(|key, _| !is_mode_rate(key));
    }
    if marks_its_own_rates(plane) {
        stamp_rate_provenance(facts, &plane.provider_id, "quota_proxy", None);
    }

    // Targets and tier suffixes come from the pre-rule view. Resolving against
    // a progressively modified map would make rule order invent billing chains.
    let before_rules = facts.clone();
    let model_id = identity
        .split_once('/')
        .map_or(identity, |(_, model)| model);
    let mut applied = Vec::new();
    for rule in plane.rules.iter().filter(|rule| rule.applies_to(model_id)) {
        let class_key = format!("rate.{}", billing_planes::class_name(rule.class));
        let target_key = rule
            .as_class
            .map(|class| format!("rate.{}", billing_planes::class_name(class)));
        let mut suffixes = BTreeSet::from([String::new()]);
        for key in before_rules.keys() {
            for base in std::iter::once(&class_key).chain(
                target_key
                    .as_ref()
                    .filter(|_| rule.state == RuleState::BilledAs),
            ) {
                if let Some(suffix) = key.strip_prefix(base) {
                    if suffix
                        .strip_prefix(".above_context.")
                        .is_some_and(|n| n.parse::<u64>().is_ok())
                    {
                        suffixes.insert(suffix.to_string());
                    }
                }
            }
        }
        for suffix in suffixes {
            let fact_key = format!("{class_key}{suffix}");
            if plane.kind == PlaneKind::Upstream
                && before_rules.contains_key(&fact_key)
                && !(reasoning_was_added && fact_key == "rate.reasoning")
            {
                // A published price, zero or tombstone is authoritative for this
                // key, not a row-level veto of rules for other missing tiers.
                continue;
            }
            let mut state = rule.state;
            let value = match rule.state {
                RuleState::BilledAs => {
                    let key = format!(
                        "{}{suffix}",
                        target_key
                            .as_ref()
                            .expect("loaded billed_as rules have a target")
                    );
                    if before_rules.contains_key(&key) {
                        fusiform_protocol::RateValue::BilledAs { key }
                    } else {
                        state = RuleState::NotEstablished;
                        fusiform_protocol::RateValue::Unpriced {
                            reason: fusiform_protocol::UnpricedReason::NotEstablished,
                            inherited_from: None,
                        }
                    }
                }
                RuleState::StatedZero => fusiform_protocol::RateValue::StatedZero {
                    inherited_from: None,
                },
                RuleState::NotEstablished => fusiform_protocol::RateValue::Unpriced {
                    reason: fusiform_protocol::UnpricedReason::NotEstablished,
                    inherited_from: None,
                },
            };
            facts.insert(
                fact_key.clone(),
                serde_json::to_value(value).expect("a rate value serialises"),
            );
            applied.push(BillingRuleWire {
                model: identity.to_string(),
                fact_key,
                state: state.as_str().to_string(),
                as_class: rule
                    .as_class
                    .map(|class| billing_planes::class_name(class).to_string()),
                source_ref: rule.source_ref.clone(),
                established_by: rule.established_by.clone(),
                established_at_ms: rule.established_at_ms,
                review_by_ms: rule.review_by_ms,
            });
        }
    }
    applied
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::mark_rates_borrowed_through_alias;
    use fusiform_core::TokenClass;
    use serde_json::{json, Value};

    fn planes() -> billing_planes::Planes {
        billing_planes::load_reporting_rejects(include_str!(
            "../../fusiform-module/data/billing-planes.json"
        ))
        .0
    }
    fn priced(units: i64) -> Value {
        json!({"state":"priced", "units":units, "exponent":9, "currency":"USD", "unit_provenance":"source"})
    }

    #[test]
    fn upstream_plane_reasoning_rule_wins_over_the_addition_but_not_a_published_rate() {
        let mut plane = planes()[&("openai".into(), "chatgpt".into())].clone();
        plane.kind = PlaneKind::Upstream;
        plane.rules = vec![billing_planes::BillingRule {
            class: TokenClass::Reasoning,
            state: RuleState::BilledAs,
            as_class: Some(TokenClass::Output),
            model_ids: None,
            ..plane.rules[0].clone()
        }];
        let mut response =
            crate::response_envelope(fusiform_core::SourceId::ModelsDev, 1, 1, vec![], vec![]);
        let (overrides, _) = crate::fact_overrides::load_reporting_rejects(include_str!(
            "../../fusiform-module/data/fact-overrides.json"
        ));
        let mut added = BTreeMap::from([
            ("capability.reasoning".into(), json!(true)),
            ("rate.output".into(), priced(100)),
        ]);
        response.fact_overrides =
            crate::fact_overrides::apply_rows(&overrides, "openai", "added", &mut added, None, &[]);
        assert_eq!(response.fact_overrides.len(), 1);
        response.models.insert("openai/added".into(), added);
        response.models.insert(
            "openai/published".into(),
            BTreeMap::from([
                ("rate.output".into(), priced(100)),
                ("rate.reasoning".into(), priced(200)),
            ]),
        );
        project_plane(
            &mut response,
            PlaneWire {
                provider_id: "openai".into(),
                auth_method: "apikey".into(),
                kind: "upstream".into(),
                source_ref: None,
                review_by_ms: None,
            },
            Some(&plane),
            &Default::default(),
            &Default::default(),
        );
        assert_eq!(
            response.models["openai/added"]["rate.reasoning"],
            json!({"state":"billed_as", "key":"rate.output"})
        );
        assert_eq!(
            response.models["openai/published"]["rate.reasoning"],
            priced(200)
        );
        assert_eq!(response.billing_rules.len(), 1);
        assert_eq!(response.billing_rules[0].model, "openai/added");
        assert!(response.fact_overrides.is_empty());
    }

    #[test]
    fn every_rule_state_uses_class_tiers_and_exact_model_scopes() {
        // Rule states and exact-model scopes the loader accepts but no shipped
        // plane uses yet. Test them on a cloned plane rather than adding an
        // invented plane to the compiled-in file, which would then be served.
        let mut plane = planes()[&("openai".into(), "chatgpt".into())].clone();
        plane.rules = vec![
            billing_planes::BillingRule {
                class: TokenClass::Output,
                state: RuleState::StatedZero,
                as_class: None,
                model_ids: Some(vec!["scoped/model".into()]),
                ..plane.rules[0].clone()
            },
            billing_planes::BillingRule {
                class: TokenClass::Reasoning,
                state: RuleState::NotEstablished,
                as_class: None,
                model_ids: None,
                ..plane.rules[0].clone()
            },
        ];
        for (model, expected) in [("scoped/model", "stated_zero"), ("other", "priced")] {
            let mut facts = BTreeMap::from([
                ("rate.output".into(), priced(100)),
                ("rate.output.above_context.42".into(), priced(200)),
                ("rate.reasoning.above_context.43".into(), priced(300)),
            ]);
            let rules = apply_billing_plane(&format!("openai/{model}"), &mut facts, &plane, false);
            for key in ["rate.output", "rate.output.above_context.42"] {
                assert_eq!(facts[key]["state"], expected);
            }
            for key in ["rate.reasoning", "rate.reasoning.above_context.43"] {
                assert_eq!(
                    facts[key],
                    json!({"state":"unpriced", "reason":"not_established"})
                );
            }
            assert_eq!(rules.len(), if model == "scoped/model" { 4 } else { 2 });
        }
    }

    #[test]
    fn billed_as_targets_are_resolved_before_any_rule_outputs() {
        // A billed-as rule points at a price the upstream published. The loader
        // already refuses a rule pointing at another rule's output; this checks
        // that evaluation also reads targets from published prices only.
        let mut plane = planes()[&("openai".into(), "chatgpt".into())].clone();
        let write = plane.rules[0].clone();
        plane.rules.insert(
            0,
            billing_planes::BillingRule {
                class: TokenClass::Input,
                state: RuleState::StatedZero,
                as_class: None,
                ..write
            },
        );
        let mut facts = BTreeMap::from([("rate.cache_write.above_context.42".into(), priced(100))]);
        let rules = apply_billing_plane("openai/test-model", &mut facts, &plane, false);
        assert_eq!(facts["rate.input"], json!({"state":"stated_zero"}));
        assert_eq!(
            facts["rate.cache_write"],
            json!({"state":"unpriced", "reason":"not_established"})
        );
        assert_eq!(
            facts["rate.cache_write.above_context.42"],
            json!({"state":"unpriced", "reason":"not_established"})
        );
        assert_eq!(rules[1].state, "not_established");
    }

    #[test]
    fn quota_proxies_do_not_erase_alias_markers() {
        let plane = &planes()[&("openai".into(), "chatgpt".into())];
        let alias = crate::aliases::Alias {
            target_provider_id: "other-provider".into(),
            target_model_id: "target-model".into(),
            model_name: None,
            wire_family: None,
            basis: "same backend model".into(),
            source_ref: "routing code".into(),
            established_at_ms: 1_000,
            review_by_ms: i64::MAX,
            reasoning_wire_ids: BTreeMap::new(),
            reasoning_default: None,
            limit_context: None,
        };
        let mut facts = BTreeMap::from([
            ("rate.input".into(), priced(100)),
            ("model.family".into(), json!("real-family")),
        ]);
        mark_rates_borrowed_through_alias(&mut facts, &alias);
        let before = facts["rate.input"].clone();
        apply_billing_plane("openai/alias-model", &mut facts, plane, false);
        assert_eq!(facts["rate.input"], before);
        assert_eq!(
            facts["rate.cache_write"],
            json!({"state":"billed_as", "key":"rate.input"})
        );
    }
}
