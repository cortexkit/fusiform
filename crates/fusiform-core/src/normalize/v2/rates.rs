//! Project only price schedules that the existing fact keys can express.

mod condition;

use std::collections::{BTreeMap, BTreeSet};

use serde_json::value::RawValue;

use super::raw::Object;
use super::{Context, DateBoundaries, FindingKey, Findings, RecordFinding};
use crate::normalize::{rate_value, NormalizedRate, RefusedFactScope};
use crate::upstream_facts::FactKey;
use crate::{ChargeBasis, MediaTokenClass, ModelKey, RateCondition, RateValue, TokenClass};
use condition::{factor_at, Decimal, Parsed};

pub(super) fn normalize_rates(
    model: &ModelKey,
    cost: Option<&RawValue>,
    modes: Option<&Object<'_>>,
    ctx: &mut Context<'_>,
    refused: &mut BTreeSet<RefusedFactScope>,
) -> Vec<NormalizedRate> {
    let mut prices = Prices {
        model: &model.model_id,
        input_audio: ctx
            .evidence
            .bills_input_audio_per_token(&model.provider_id, &model.model_id),
        output_audio: ctx
            .evidence
            .bills_output_audio_per_token(&model.provider_id, &model.model_id),
        findings: &mut ctx.findings,
        dates: &mut ctx.dates,
        refused,
        rates: Vec::new(),
        base: BTreeMap::new(),
        overrides: BTreeMap::new(),
        text_thresholds: BTreeSet::new(),
        modes: Vec::new(),
        mode_prices: BTreeMap::new(),
        shadowed_prices: BTreeMap::new(),
        mode_factors: BTreeMap::new(),
        date_factors: Vec::new(),
        refused_date_factors: Vec::new(),
    };
    if let Some(modes) = modes {
        prices.read_modes(modes);
    }
    if let Some(cost) = cost.and_then(|raw| prices.cost(raw, None)) {
        prices.read_cost(&cost, None);
        prices.read_multipliers(&cost);
    }
    prices.finish()
}

struct Mode<'raw> {
    name: String,
    tier: String,
    cost: Option<&'raw RawValue>,
}

struct Price<'raw> {
    path: String,
    ttl: Option<String>,
    raw: &'raw RawValue,
}

struct Prices<'a, 'raw> {
    model: &'a str,
    input_audio: bool,
    output_audio: bool,
    findings: &'a mut Findings,
    dates: &'a mut DateBoundaries,
    refused: &'a mut BTreeSet<RefusedFactScope>,
    rates: Vec<NormalizedRate>,
    base: BTreeMap<ChargeBasis, Price<'raw>>,
    overrides: BTreeMap<(RateCondition, ChargeBasis), Price<'raw>>,
    text_thresholds: BTreeSet<u64>,
    modes: Vec<Mode<'raw>>,
    mode_prices: BTreeMap<(String, ChargeBasis), Decimal>,
    shadowed_prices: BTreeMap<(String, ChargeBasis), Decimal>,
    mode_factors: BTreeMap<ChargeBasis, BTreeMap<String, Vec<Decimal>>>,
    date_factors: Vec<&'raw RawValue>,
    refused_date_factors: Vec<Option<&'raw RawValue>>,
}

/// Prices of a service level above a context threshold, each with the name that
/// a finding gives it.
type CombinedPrices = BTreeMap<(ChargeBasis, u64, String), (String, Result<Decimal, String>)>;

struct Schedule<'a> {
    role: &'static str,
    unit: &'a str,
    token_basis: Option<ChargeBasis>,
    established: bool,
}

enum ConditionUse<'a> {
    Override {
        role: &'a str,
        owner: Option<&'a str>,
    },
    Multiplier,
}

enum ActiveCondition {
    Rate(RateCondition),
    /// Part of the current price of every request.
    Now,
}

impl<'raw> Prices<'_, 'raw> {
    fn finding(&mut self, key: FindingKey) {
        self.findings.add(key, Some(self.model));
    }

    fn refuse(&mut self, scope: RefusedFactScope, role: &str, detail: impl Into<String>) {
        self.refused.insert(scope);
        self.report_refused_price(role, detail);
    }

    fn report_refused_price(&mut self, role: &str, detail: impl Into<String>) {
        self.finding(FindingKey::RefusedPrice {
            role: role.to_owned(),
            detail: detail.into(),
        });
    }

    fn admit_mode(&mut self, name: &str) -> bool {
        if fusiform_protocol::ServiceTier::from_name(name).is_some() {
            return true;
        }
        self.refuse(
            scope(Some(name)),
            name,
            format!("unsupported mode name {name:?}"),
        );
        false
    }

    fn cost(&mut self, raw: &'raw RawValue, owner: Option<&str>) -> Option<Object<'raw>> {
        match Object::parse(raw) {
            Ok(cost) => Some(cost),
            Err(_) => {
                self.refuse(scope(owner), "cost", "cost is not an object");
                None
            }
        }
    }

    fn price_object(
        &mut self,
        raw: Option<&'raw RawValue>,
        owner: Option<&str>,
        path: &str,
    ) -> Option<Object<'raw>> {
        match Object::parse(raw?) {
            Ok(object) => Some(object),
            Err(_) => {
                self.refuse(scope(owner), path, "price member is not an object");
                None
            }
        }
    }

    fn read_modes(&mut self, modes: &Object<'raw>) {
        for (name, raw) in &modes.0 {
            let Ok(mode) = Object::parse(raw) else {
                self.refuse(scope(Some(name)), name, "mode is not an object");
                continue;
            };
            let tier = if let Some(raw) = mode.raw("service_tier") {
                let Some(tier) = condition::read_name(raw) else {
                    self.refuse(
                        scope(Some(name)),
                        name,
                        format!("invalid service_tier: {}", raw.get()),
                    );
                    continue;
                };
                tier
            } else {
                name.clone()
            };
            let cost = mode.raw("cost");
            self.modes.push(Mode {
                name: name.clone(),
                tier,
                cost,
            });
            if !self.admit_mode(name) {
                continue;
            }
            if let Some(cost) = cost.and_then(|raw| self.cost(raw, Some(name))) {
                self.read_cost(&cost, Some(name));
                if cost.raw("multipliers").is_some() {
                    self.refuse(
                        scope(Some(name)),
                        name,
                        "multipliers inside a named mode are not representable",
                    );
                }
            }
        }
    }

    fn read_cost(&mut self, cost: &Object<'raw>, owner: Option<&str>) {
        use ChargeBasis::{PerMillionMediaTokens, PerMillionTokens};
        for (role, token_basis, established) in [
            (
                "text.input",
                Some(PerMillionTokens {
                    class: TokenClass::Input,
                }),
                true,
            ),
            (
                "text.output",
                Some(PerMillionTokens {
                    class: TokenClass::Output,
                }),
                true,
            ),
            (
                "audio.input",
                Some(PerMillionTokens {
                    class: TokenClass::InputAudio,
                }),
                self.input_audio,
            ),
            (
                "audio.output",
                Some(PerMillionTokens {
                    class: TokenClass::OutputAudio,
                }),
                self.output_audio,
            ),
            (
                "image.input",
                Some(PerMillionMediaTokens {
                    class: MediaTokenClass::InputImage,
                }),
                true,
            ),
            (
                "image.output",
                Some(PerMillionMediaTokens {
                    class: MediaTokenClass::OutputImage,
                }),
                true,
            ),
            (
                "video.input",
                Some(PerMillionMediaTokens {
                    class: MediaTokenClass::InputVideo,
                }),
                true,
            ),
            (
                "video.output",
                Some(PerMillionMediaTokens {
                    class: MediaTokenClass::OutputVideo,
                }),
                true,
            ),
            ("web_search", None, true),
        ] {
            let block = if let Some((modality, direction)) = role.split_once('.') {
                self.price_object(cost.raw(modality), owner, modality)
                    .and_then(|entry| self.price_object(entry.raw(direction), owner, role))
            } else {
                self.price_object(cost.raw(role), owner, role)
            };
            let Some(block) = block else { continue };
            let unit = block.read::<String>("unit");
            let unit = match (unit.as_deref(), block.raw("unit")) {
                (Some(unit), _) => unit,
                (None, Some(_)) => {
                    self.refuse(scope(owner), role, "price unit is not a string");
                    continue;
                }
                (None, None) if role == "web_search" => "thousand_searches",
                (None, None) => "token",
            };
            let schedule = Schedule {
                role,
                unit,
                token_basis,
                established,
            };
            if block.raw("when").is_some() {
                self.refuse(
                    scope(owner),
                    role,
                    "when belongs on an override, not the base price",
                );
                continue;
            }
            self.read_fields(&schedule, &block, &RateCondition::Always, owner);
            if let Some(raw) = block.raw("overrides") {
                let Ok(rules) = serde_json::from_str::<Vec<&RawValue>>(raw.get()) else {
                    self.refuse(scope(owner), role, "overrides is not an array");
                    continue;
                };
                for rule in rules {
                    let Ok(rule) = Object::parse(rule) else {
                        self.refuse(scope(owner), role, "override is not an object");
                        continue;
                    };
                    match self.read_condition(&rule, ConditionUse::Override { role, owner }) {
                        Some(ActiveCondition::Rate(condition)) => {
                            match condition {
                                RateCondition::MinContextTokens { tokens }
                                    if matches!(role, "text.input" | "text.output")
                                        && unit == "token" =>
                                {
                                    self.text_thresholds.insert(tokens);
                                }
                                _ => {}
                            }
                            self.read_fields(&schedule, &rule, &condition, owner)
                        }
                        Some(ActiveCondition::Now) => {
                            self.read_fields(&schedule, &rule, &RateCondition::Always, owner)
                        }
                        None => {}
                    }
                }
            }
        }
    }

    fn read_condition(
        &mut self,
        rule: &Object<'raw>,
        context: ConditionUse<'_>,
    ) -> Option<ActiveCondition> {
        let (role, owner) = match context {
            ConditionUse::Override { role, owner } => (role, owner),
            ConditionUse::Multiplier => ("multipliers", None),
        };
        let Some(when) = rule.object("when") else {
            self.refuse(scope(owner), role, "missing or malformed when");
            return None;
        };
        let Some(when) = condition::for_ordinary_request(when) else {
            return Some(ActiveCondition::Now);
        };
        let parsed = match context {
            ConditionUse::Override { .. } => condition::parse_override(&when),
            ConditionUse::Multiplier => match condition::parse_multiplier(&when) {
                Ok((_, Some(date))) if !date.is_active(self.dates) => return None,
                Ok((parsed, _)) => Ok(parsed),
                Err(detail) => Err(detail),
            },
        };
        match parsed {
            Ok(Parsed::Date(gate)) => gate.is_active(self.dates).then_some(ActiveCondition::Now),
            Ok(Parsed::Rate(condition))
                if owner.is_none() || condition == RateCondition::Always =>
            {
                Some(ActiveCondition::Rate(condition))
            }
            Ok(_) => {
                self.report_refused_price(
                    role,
                    format!(
                        "condition inside named mode cannot be represented: {}",
                        rule.raw("when").unwrap().get()
                    ),
                );
                None
            }
            Err(detail) => {
                // A multiplier selected only by time may change the default
                // request's price; an unsupported request variant does not.
                if matches!(context, ConditionUse::Multiplier) && condition::is_date_only(&when) {
                    self.refused_date_factors.push(rule.raw("factor"));
                }
                self.report_refused_price(role, detail);
                None
            }
        }
    }

    fn read_fields(
        &mut self,
        schedule: &Schedule<'_>,
        fields: &Object<'raw>,
        condition: &RateCondition,
        owner: Option<&str>,
    ) {
        let role = schedule.role;
        self.add(
            schedule,
            condition,
            owner,
            format!("{role}.price"),
            fields.raw("price"),
            None,
        );
        if role.ends_with(".output") {
            let reasoning = Schedule {
                token_basis: (role == "text.output").then_some(ChargeBasis::PerMillionTokens {
                    class: TokenClass::Reasoning,
                }),
                established: true,
                ..*schedule
            };
            self.add(
                &reasoning,
                condition,
                owner,
                format!("{role}.reasoning"),
                fields.raw("reasoning"),
                None,
            );
        }
        if let Some(cache) = self.price_object(fields.raw("cache"), owner, &format!("{role}.cache"))
        {
            self.cache(schedule, condition, owner, &cache);
        }
    }
}

impl<'raw> Prices<'_, 'raw> {
    fn add(
        &mut self,
        schedule: &Schedule<'_>,
        condition: &RateCondition,
        owner: Option<&str>,
        path: String,
        raw: Option<&'raw RawValue>,
        ttl: Option<String>,
    ) {
        let Some(raw) = raw else { return };
        let role = path.strip_suffix(".price").unwrap_or(&path);
        let basis = match (schedule.unit, role) {
            ("token", _) if schedule.established => schedule.token_basis.clone(),
            ("token", _) => {
                self.finding(FindingKey::UnattributableChargeUnit {
                    role: role.to_owned(),
                });
                // An unpriced base audio marker does not assert any billing unit.
                if owner.is_none() && *condition == RateCondition::Always {
                    if let Some(basis @ ChargeBasis::PerMillionTokens { .. }) =
                        &schedule.token_basis
                    {
                        self.rates.push(NormalizedRate {
                            basis: basis.clone(),
                            condition: RateCondition::Always,
                            value: RateValue::Unpriced {
                                reason: crate::UnpricedReason::UnknownChargeBasis,
                                inherited_from: None,
                            },
                        });
                    }
                }
                return;
            }
            ("character", "text.input") => Some(ChargeBasis::PerCharacter),
            ("second", "audio.input") => Some(ChargeBasis::PerSecond),
            ("minute", "audio.input") => Some(ChargeBasis::PerMinute),
            // Realtime vendors publish video time as an add-on to the audio
            // time rate, so it gets its own key rather than the audio one.
            ("minute", "video.input") => Some(ChargeBasis::PerVideoMinute),
            (
                "character" | "second" | "minute" | "image" | "megapixel" | "thousand_searches",
                _,
            ) => None,
            _ => {
                self.finding(FindingKey::UnknownCostUnit {
                    role: role.to_owned(),
                    value: schedule.unit.to_owned(),
                });
                return;
            }
        };
        let Some(basis) = basis else {
            self.finding(FindingKey::UnservedCost {
                role: role.to_owned(),
                unit: schedule.unit.to_owned(),
            });
            return;
        };
        if schedule.unit != "token" && (owner.is_some() || *condition != RateCondition::Always) {
            let detail = "conditional rate has no admitted key for this unit";
            match condition {
                RateCondition::Mode { name } => {
                    for (name, _) in self.targets(name) {
                        self.refuse(scope(Some(&name)), role, detail);
                    }
                }
                // No other price depends on it, so nothing else is withheld.
                RateCondition::ModeAboveContext { .. } => self.report_refused_price(role, detail),
                _ => self.refuse(scope(owner), role, detail),
            }
            return;
        }
        if let Some(name) = owner {
            match Decimal::parse(raw) {
                Ok(value) => {
                    self.mode_prices.insert((name.to_owned(), basis), value);
                }
                Err(detail) => self.refuse(scope(owner), role, detail),
            }
            return;
        }
        let price = Price { path, ttl, raw };
        if *condition == RateCondition::Always {
            self.base.insert(basis, price);
        } else {
            self.overrides.insert((condition.clone(), basis), price);
        }
    }

    fn cache(
        &mut self,
        schedule: &Schedule<'_>,
        condition: &RateCondition,
        owner: Option<&str>,
        cache: &Object<'raw>,
    ) {
        let role = schedule.role;
        let explicit = self.price_object(
            cache.raw("explicit"),
            owner,
            &format!("{role}.cache.explicit"),
        );
        let (read, write, established) = match role {
            "text.input" => (
                Some(ChargeBasis::PerMillionTokens {
                    class: TokenClass::CacheRead,
                }),
                Some(ChargeBasis::PerMillionTokens {
                    class: TokenClass::CacheWrite,
                }),
                true,
            ),
            "audio.input" => (
                Some(ChargeBasis::PerMillionMediaTokens {
                    class: MediaTokenClass::CachedInputAudio,
                }),
                None,
                self.input_audio,
            ),
            "image.input" => (
                Some(ChargeBasis::PerMillionMediaTokens {
                    class: MediaTokenClass::CachedInputImage,
                }),
                None,
                true,
            ),
            "video.input" => (
                Some(ChargeBasis::PerMillionMediaTokens {
                    class: MediaTokenClass::CachedInputVideo,
                }),
                None,
                true,
            ),
            _ => (None, None, true),
        };
        let read = Schedule {
            token_basis: read,
            established,
            ..*schedule
        };
        self.add(
            &read,
            condition,
            owner,
            format!("{role}.cache.read"),
            cache.raw("read"),
            None,
        );
        let write = Schedule {
            token_basis: write,
            established: true,
            ..*schedule
        };
        let write_price = cache
            .raw("write")
            .map(|raw| ("cache.write", raw))
            .or_else(|| {
                explicit
                    .as_ref()?
                    .raw("write")
                    .map(|raw| ("cache.explicit.write", raw))
            });
        if let Some((path, raw)) = write_price {
            // Preserve document order: the first listed TTL is the default.
            let (price, ttl) = Object::parse(raw)
                .ok()
                .and_then(|prices| prices.0.into_iter().next())
                .map_or((raw, None), |(ttl, price)| (price, Some(ttl)));
            self.add(
                &write,
                condition,
                owner,
                format!("{role}.{path}"),
                Some(price),
                ttl,
            );
        }
        for (path, price) in [
            ("cache.storage", cache.raw("storage")),
            (
                "cache.explicit.read",
                explicit.as_ref().and_then(|entry| entry.raw("read")),
            ),
            (
                "cache.explicit.storage",
                explicit.as_ref().and_then(|entry| entry.raw("storage")),
            ),
        ] {
            if price.is_some() {
                self.finding(FindingKey::UnservedCost {
                    role: format!("{role}.{path}"),
                    unit: schedule.unit.to_owned(),
                });
            }
        }
    }

    fn targets(&mut self, tier: &str) -> Vec<(String, ModeSource)> {
        // A declared alias is the spelling clients already use. A synthetic
        // tier key alongside it would describe the same request twice.
        let mut targets: Vec<_> = self
            .modes
            .iter()
            .filter(|mode| mode.tier == tier)
            .map(|mode| {
                (
                    mode.name.clone(),
                    if mode.cost.is_some() {
                        ModeSource::OwnCost
                    } else {
                        ModeSource::BaseCost
                    },
                )
            })
            .collect();
        if targets.is_empty() {
            // A declared mode's name may be the label of a different service
            // tier. They can share a key only if the published prices agree.
            let source = if self.modes.iter().any(|mode| mode.name == tier) {
                ModeSource::ShadowedTier
            } else {
                ModeSource::Tier
            };
            targets.push((tier.to_owned(), source));
        }
        // The tier label may be an internal alias for a supported request
        // mode; admission applies to the name that would reach the fact key.
        targets.retain(|(name, _)| self.admit_mode(name));
        targets
    }

    fn read_multipliers(&mut self, cost: &Object<'raw>) {
        let Some(raw) = cost.raw("multipliers") else {
            return;
        };
        let Ok(rules) = serde_json::from_str::<Vec<&RawValue>>(raw.get()) else {
            self.refuse(scope(None), "multipliers", "multipliers is not an array");
            return;
        };
        let mut products = BTreeMap::new();
        let mut shadowed = BTreeMap::new();
        let mut derived = BTreeSet::new();
        let mut tiers = Vec::new();
        for raw in rules {
            let Ok(rule) = Object::parse(raw) else {
                self.refuse(scope(None), "multipliers", "multiplier is not an object");
                continue;
            };
            let Some(condition) = self.read_condition(&rule, ConditionUse::Multiplier) else {
                continue;
            };
            match condition {
                ActiveCondition::Now => match rule.raw("factor") {
                    Some(factor) => self.date_factors.push(factor),
                    None => self.refuse(scope(None), "multipliers", "missing multiplier factor"),
                },
                ActiveCondition::Rate(RateCondition::Mode { name }) => {
                    tiers.push((name, rule.raw("factor")))
                }
                ActiveCondition::Rate(RateCondition::MinContextTokens { .. }) => self
                    .report_refused_price(
                        "multipliers",
                        "a context-tier multiplier cannot be represented",
                    ),
                ActiveCondition::Rate(_) => self.refuse(
                    scope(None),
                    "multipliers",
                    "an unconditional multiplier cannot be represented",
                ),
            }
        }
        for (tier, factor) in tiers {
            for (name, source) in self.targets(&tier) {
                if source == ModeSource::BaseCost && !derived.insert(name.clone()) {
                    continue;
                }
                let prices = if source == ModeSource::ShadowedTier {
                    &mut shadowed
                } else {
                    &mut products
                };
                if let Err(detail) = self.multiply(factor, &name, source, prices) {
                    self.refuse(scope(Some(&name)), "multipliers", detail);
                }
            }
        }
        self.mode_prices.extend(products);
        self.shadowed_prices.extend(shadowed);
    }

    fn multiply(
        &mut self,
        factor: Option<&RawValue>,
        name: &str,
        source: ModeSource,
        products: &mut BTreeMap<(String, ChargeBasis), Decimal>,
    ) -> Result<(), String> {
        let factor = factor.ok_or("missing multiplier factor")?;
        let mut matched = false;
        for (basis, base) in &self.base {
            let Some(factor) = factor_at(factor, &base.path, base.ttl.as_deref()) else {
                continue;
            };
            matched = true;
            if basis.unit_denominator().is_some() {
                return Err(format!(
                    "{} has no admitted key for a conditional unit price",
                    base.path
                ));
            }
            // Only a declared mode without its own cost inherits a multiplier
            // for a role with an explicit context override. Keep rejecting
            // other sources rather than creating new standalone mode rates.
            if source != ModeSource::BaseCost
                && self.overrides.keys().any(|(condition, role)| {
                    role == basis && matches!(condition, RateCondition::MinContextTokens { .. })
                })
            {
                return Err(format!("multiplier on tiered price {}", base.path));
            }
            let factor = Decimal::parse(factor)?;
            // A mode's own cost takes precedence over a multiplier.
            if source == ModeSource::OwnCost {
                continue;
            }
            let key = (name.to_owned(), basis.clone());
            let amount = match products.get(&key) {
                Some(amount) => *amount,
                None => self.dated_amount(base)?,
            };
            if self.refuses_dated_price(base) {
                self.refused.extend(rate_scope(
                    basis,
                    &RateCondition::Mode {
                        name: name.to_owned(),
                    },
                ));
            }
            products.insert(key, amount.product(factor)?);
            if source != ModeSource::ShadowedTier {
                self.mode_factors
                    .entry(basis.clone())
                    .or_default()
                    .entry(name.to_owned())
                    .or_default()
                    .push(factor);
            }
        }
        if !matched {
            return Err("multiplier factor names no priced base roles".to_owned());
        }
        Ok(())
    }

    fn dated_amount(&self, price: &Price<'_>) -> Result<Decimal, String> {
        let mut amount = Decimal::parse(price.raw)?;
        for factor in &self.date_factors {
            if let Some(factor) = factor_at(factor, &price.path, price.ttl.as_deref()) {
                amount = amount.product(Decimal::parse(factor)?)?;
            }
        }
        Ok(amount)
    }

    fn refuses_dated_price(&self, price: &Price<'_>) -> bool {
        self.refused_date_factors.iter().any(|factor| {
            factor
                .is_none_or(|factor| factor_at(factor, &price.path, price.ttl.as_deref()).is_some())
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ModeSource {
    OwnCost,
    BaseCost,
    Tier,
    ShadowedTier,
}

fn scope(mode: Option<&str>) -> RefusedFactScope {
    mode.map_or(RefusedFactScope::BaseAndTierRates, |name| {
        RefusedFactScope::ModeRates(Some(name.to_owned()))
    })
}

fn rate_scope(basis: &ChargeBasis, condition: &RateCondition) -> Option<RefusedFactScope> {
    FactKey::for_rate(basis, condition).map(RefusedFactScope::Fact)
}

fn combined_key((basis, tokens, name): &(ChargeBasis, u64, String)) -> FactKey {
    let condition = RateCondition::ModeAboveContext {
        tokens: *tokens,
        name: name.clone(),
    };
    FactKey::for_rate(basis, &condition).expect("conditional token rate")
}

impl Prices<'_, '_> {
    fn finish(mut self) -> Vec<NormalizedRate> {
        let overrides = std::mem::take(&mut self.overrides);
        let base = std::mem::take(&mut self.base);
        let mut bands = Vec::new();
        let mut stated = CombinedPrices::new();
        let mut shadowed = CombinedPrices::new();
        // A text override names a context band even if it only prices cache.
        // Carry both text prices into the band unless the band overrides one.
        // Cache and reasoning prices get tier keys only when written for it.
        let text_pair = [TokenClass::Input, TokenClass::Output]
            .map(|class| ChargeBasis::PerMillionTokens { class });
        for tokens in std::mem::take(&mut self.text_thresholds) {
            let condition = RateCondition::MinContextTokens { tokens };
            for basis in &text_pair {
                if !overrides.contains_key(&(condition.clone(), basis.clone())) {
                    if let Some(price) = base.get(basis) {
                        self.publish_band(basis.clone(), tokens, price, &mut bands);
                    }
                }
            }
        }
        for (basis, price) in base {
            if self.refuses_dated_price(&price) {
                self.refused
                    .extend(rate_scope(&basis, &RateCondition::Always));
            }
            self.publish(
                basis,
                RateCondition::Always,
                &price.path,
                self.dated_amount(&price),
            );
        }
        for ((condition, basis), price) in overrides {
            if let RateCondition::Mode { name: tier } = condition {
                let amount = self.dated_amount(&price);
                for (name, source) in self.targets(&tier) {
                    if self.refuses_dated_price(&price) {
                        self.refused.extend(rate_scope(
                            &basis,
                            &RateCondition::Mode { name: name.clone() },
                        ));
                    }
                    match &amount {
                        Ok(amount) => {
                            let prices = if source == ModeSource::ShadowedTier {
                                &mut self.shadowed_prices
                            } else {
                                &mut self.mode_prices
                            };
                            let slot = prices
                                .entry((name.clone(), basis.clone()))
                                .or_insert(*amount);
                            if slot != amount {
                                self.refuse(
                                    scope(Some(&name)),
                                    &price.path,
                                    format!("conflicting prices for mode {name}"),
                                );
                            }
                        }
                        Err(detail) => self.refuse(scope(Some(&name)), &price.path, detail),
                    }
                }
            } else if let RateCondition::ModeAboveContext { tokens, name: tier } = condition {
                let amount = self.dated_amount(&price);
                for (name, source) in self.targets(&tier) {
                    if self.refuses_dated_price(&price) {
                        self.refused.extend(rate_scope(
                            &basis,
                            &RateCondition::ModeAboveContext {
                                tokens,
                                name: name.clone(),
                            },
                        ));
                    }
                    let prices = if source == ModeSource::ShadowedTier {
                        &mut shadowed
                    } else {
                        &mut stated
                    };
                    prices.insert(
                        (basis.clone(), tokens, name),
                        (price.path.clone(), amount.clone()),
                    );
                }
            } else if let RateCondition::MinContextTokens { tokens } = condition {
                self.publish_band(basis, tokens, &price, &mut bands);
            } else {
                self.publish(basis, condition, &price.path, self.dated_amount(&price));
            }
        }
        for ((name, basis), amount) in std::mem::take(&mut self.shadowed_prices) {
            if self.mode_prices.get(&(name.clone(), basis.clone())) != Some(&amount) {
                self.refuse(
                    scope(Some(&name)),
                    &format!("{basis:?}"),
                    format!("conflicting prices for tier and declared mode both named {name}"),
                );
            }
        }
        for ((name, basis), amount) in std::mem::take(&mut self.mode_prices) {
            let role = format!("{basis:?}");
            self.publish(basis, RateCondition::Mode { name }, &role, Ok(amount));
        }
        self.publish_combined(bands, stated, shadowed);
        self.rates
    }

    fn publish_band(
        &mut self,
        basis: ChargeBasis,
        tokens: u64,
        price: &Price<'_>,
        bands: &mut Vec<(ChargeBasis, u64, Decimal)>,
    ) {
        let condition = RateCondition::MinContextTokens { tokens };
        if self.refuses_dated_price(price) {
            self.refused.extend(rate_scope(&basis, &condition));
        }
        let amount = self.dated_amount(price);
        if let Ok(amount) = amount {
            bands.push((basis.clone(), tokens, amount));
        }
        self.publish(basis, condition, &price.path, amount);
    }

    /// Publish the prices of a service level above a context threshold: the
    /// `stated` ones, and for the other levels and bands the band price times
    /// the level's multipliers.
    fn publish_combined(
        &mut self,
        bands: Vec<(ChargeBasis, u64, Decimal)>,
        stated: CombinedPrices,
        shadowed: CombinedPrices,
    ) {
        let mode_factors = std::mem::take(&mut self.mode_factors);
        let mut prices = stated;
        for (basis, tokens, amount) in bands {
            let Some(modes) = mode_factors.get(&basis) else {
                continue;
            };
            for (name, factors) in modes {
                let slot = (basis.clone(), tokens, name.clone());
                // The source's own price wins. One that can't be read is
                // refused, not replaced by a derived guess.
                if prices.contains_key(&slot) {
                    continue;
                }
                let key = combined_key(&slot);
                if self.has_refused_dated_rate(&basis, &RateCondition::MinContextTokens { tokens })
                {
                    self.refused.insert(RefusedFactScope::Fact(key));
                    continue;
                }
                // Reuse the factors, not the ratio of rounded mode and base prices.
                let amount = factors
                    .iter()
                    .try_fold(amount, |amount, factor| amount.product(*factor));
                prices.insert(slot, (key.as_str().to_owned(), amount));
            }
        }
        // A service tier can carry the name of a mode declared for another
        // tier. They can share a key only if the published prices agree.
        for (slot, (path, amount)) in shadowed {
            if prices.get(&slot).map(|(_, price)| price) != Some(&amount) {
                let (_, _, name) = &slot;
                self.refuse(
                    RefusedFactScope::Fact(combined_key(&slot)),
                    &path,
                    format!("conflicting prices for tier and declared mode both named {name}"),
                );
            }
        }
        for (slot, (path, amount)) in prices {
            // A refused mode or band must not produce a combined rate.
            let key = combined_key(&slot);
            if self.refused.iter().any(|scope| scope.covers(&key)) {
                continue;
            }
            let (basis, tokens, name) = slot;
            self.publish(
                basis,
                RateCondition::ModeAboveContext { tokens, name },
                &path,
                amount,
            );
        }
    }

    fn has_refused_dated_rate(&self, basis: &ChargeBasis, condition: &RateCondition) -> bool {
        !self.refused_date_factors.is_empty()
            && rate_scope(basis, condition).is_some_and(|scope| self.refused.contains(&scope))
    }

    fn publish(
        &mut self,
        basis: ChargeBasis,
        condition: RateCondition,
        role: &str,
        amount: Result<Decimal, String>,
    ) {
        if self.has_refused_dated_rate(&basis, &condition) {
            return;
        }
        let parsed = amount.and_then(|amount| {
            rate_value(self.model, role, &amount.literal()).map_err(|e| e.to_string())
        });
        match parsed {
            Ok(mut value) => {
                if let RateValue::Priced { per, .. } = &mut value {
                    *per = basis.unit_denominator();
                }
                self.rates.push(NormalizedRate {
                    basis,
                    condition,
                    value,
                });
            }
            Err(detail) => {
                let scope = match &condition {
                    RateCondition::ModeAboveContext { .. } => RefusedFactScope::Fact(
                        FactKey::for_rate(&basis, &condition).expect("conditional token rate"),
                    ),
                    RateCondition::Mode { name } => scope(Some(name)),
                    _ => scope(None),
                };
                self.refuse(scope, role, detail);
            }
        }
    }
}
