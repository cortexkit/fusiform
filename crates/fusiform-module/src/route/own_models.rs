use super::*;
use fusiform_protocol::{
    OwnModelInput, OwnPriceChoice, OwnPriceFrom, OwnRemoveRequest, OwnSaveRequest, OwnWriteReply,
    Recognition, RecognitionCandidate, RecognitionKind, RecognitionPrice, RecognizeReply,
    RecognizeRequest, CODE_PROVIDER_REMOVED, OWN_REQUEST_ID_MAX_LEN,
};
use fusiform_store::{OwnModelClaims, OwnModelEra, OwnModelPrice, OwnWriteOutcome};
use serde_json::{json, Number, Value};

const INPUT: &str = "rate.input";
const OUTPUT: &str = "rate.output";
const CACHE: &str = "rate.cache_read";
const CACHE_WRITE: &str = "rate.cache_write";
const REASONING: &str = "rate.reasoning";

pub(super) fn save(store: &CatalogStore, body: &[u8]) -> Result<OwnWriteReply, RouteError> {
    let request: OwnSaveRequest = parse(body)?;
    if request.request_id.as_ref().is_some_and(|id| {
        id.is_empty()
            || id.chars().take(OWN_REQUEST_ID_MAX_LEN + 1).count() > OWN_REQUEST_ID_MAX_LEN
    }) {
        return Err(RouteError::bad_request(format!(
            "request_id must have 1 to {OWN_REQUEST_ID_MAX_LEN} characters"
        )));
    }
    let request_id = request
        .request_id
        .as_deref()
        .filter(|_| request.provider_id.is_none());
    if let Some(key) = request_id {
        // A replay returns the first provider even if the new claims would
        // otherwise be rejected. The writer also checks the key at commit.
        if let Some(provider_id) = store
            .own_provider_for_request(key)
            .map_err(|e| store_error(&e))?
        {
            return Ok(OwnWriteReply {
                provider_id,
                dry_run: request.dry_run,
            });
        }
    }
    if request.name.trim().is_empty() || request.wire_family.trim().is_empty() {
        return Err(RouteError::bad_request(
            "name and wire_family must not be empty",
        ));
    }
    let mut models = BTreeMap::new();
    for model in &request.models {
        let claims = claims(&request, model)?;
        if models.insert(model.id.clone(), claims).is_some() {
            return Err(RouteError::bad_request("models contains a duplicate id"));
        }
    }
    replace(
        store,
        request.provider_id.as_deref(),
        request_id,
        Some(&models),
        request.dry_run,
    )
}

pub(super) fn remove(store: &CatalogStore, body: &[u8]) -> Result<OwnWriteReply, RouteError> {
    let request: OwnRemoveRequest = parse(body)?;
    replace(
        store,
        Some(&request.provider_id),
        None,
        None,
        request.dry_run,
    )
}

fn parse<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, RouteError> {
    serde_json::from_slice(body)
        .map_err(|e| RouteError::bad_request(format!("request did not parse: {e}")))
}

fn replace(
    store: &CatalogStore,
    provider: Option<&str>,
    request_id: Option<&str>,
    models: Option<&BTreeMap<String, OwnModelClaims>>,
    dry_run: bool,
) -> Result<OwnWriteReply, RouteError> {
    let provider_id = match store
        .replace_own_models(provider, request_id, models, read_clock().0, dry_run)
        .map_err(|e| store_error(&e))?
    {
        OwnWriteOutcome::Provider(id) => id,
        OwnWriteOutcome::Unknown => return Err(RouteError::no_coverage("unknown own provider id")),
        OwnWriteOutcome::Removed => {
            return Err(RouteError {
                code: CODE_PROVIDER_REMOVED,
                message: "this own provider was removed; save without provider_id and with a new request_id (or none) to add a new one".into(),
            });
        }
    };
    Ok(OwnWriteReply {
        provider_id,
        dry_run,
    })
}

fn claims(request: &OwnSaveRequest, model: &OwnModelInput) -> Result<OwnModelClaims, RouteError> {
    if model.id.is_empty() || model.context == 0 || model.output == Some(0) {
        return Err(RouteError::bad_request(
            "a model requires an id, a positive context and, if supplied, a positive output limit",
        ));
    }
    let canonical_id = model.canonical_id.clone();
    if canonical_id
        .as_deref()
        .is_some_and(|id| maker_identity(id).is_none())
    {
        return Err(RouteError::bad_request(
            "canonical_id must name a published maker and model as maker/model",
        ));
    }
    let price = match &model.price {
        Some(OwnPriceChoice::Maker) if request.costs_nothing || canonical_id.is_none() => {
            return Err(RouteError::bad_request(
                "maker pricing requires canonical_id and cannot be combined with costs_nothing",
            ));
        }
        Some(OwnPriceChoice::Maker) => Some(OwnModelPrice::Maker),
        Some(OwnPriceChoice::Typed {
            input,
            output,
            cached_input,
            cache_write,
            reasoning,
        }) => {
            let input = nano_usd(input)?;
            let output = nano_usd(output)?;
            let cached_input = cached_input.as_ref().map(nano_usd).transpose()?;
            let cache_write = cache_write.as_ref().map(nano_usd).transpose()?;
            let reasoning = reasoning.as_ref().map(nano_usd).transpose()?;
            if request.costs_nothing
                && (input != 0
                    || output != 0
                    || [cached_input, cache_write, reasoning]
                        .into_iter()
                        .flatten()
                        .any(|price| price != 0))
            {
                return Err(RouteError::bad_request(
                    "costs_nothing cannot be combined with nonzero prices",
                ));
            }
            Some(OwnModelPrice::Typed {
                input,
                output,
                cached_input,
                cache_write,
                reasoning,
            })
        }
        None => None,
    };
    Ok(OwnModelClaims {
        provider_name: request.name.clone(),
        model_name: model.name.clone(),
        wire_family: request.wire_family.clone(),
        costs_nothing: request.costs_nothing,
        context: model.context,
        output: model.output,
        tool_call: model.tool_call,
        input: model.input.clone(),
        canonical_id,
        price,
    })
}

fn nano_usd(price: &Number) -> Result<i64, RouteError> {
    let error = || {
        RouteError::bad_request("prices must be nonnegative USD per million tokens, exactly representable in integer nanodollars")
    };
    let text = price.to_string();
    if text.starts_with('-') {
        return Err(error());
    }
    let (mantissa, exponent) = text.split_once(['e', 'E']).unwrap_or((&text, "0"));
    let (whole, fractional) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{whole}{fractional}");
    let significant = digits.trim_start_matches('0');
    if significant.is_empty() {
        return Ok(0);
    }
    let stripped = significant.trim_end_matches('0');
    let trailing = (significant.len() - stripped.len()) as i64;
    let scale = exponent
        .parse::<i64>()
        .map_err(|_| error())?
        .checked_add(
            i64::from(fusiform_protocol::money::NANO_EXPONENT) - fractional.len() as i64 + trailing,
        )
        .ok_or_else(error)?;
    if !(0..19).contains(&scale) {
        return Err(error());
    }
    stripped
        .parse::<i64>()
        .ok()
        .and_then(|n| n.checked_mul(10_i64.pow(scale as u32)))
        .ok_or_else(error)
}

fn priced(units: i64) -> Value {
    json!({"state":"priced","units":units,"exponent":fusiform_protocol::money::NANO_EXPONENT,
        "currency":"USD","unit_provenance":{"kind":"stated"}})
}

fn token_fallbacks(facts: &mut curate::Facts) {
    let (Some(input), Some(_)) = (facts.get(INPUT), facts.get(OUTPUT)) else {
        return;
    };
    let input = input.clone();
    facts.entry(CACHE.into()).or_insert(input);
    for (role, baseline) in [(CACHE_WRITE, INPUT), (REASONING, OUTPUT)] {
        facts
            .entry(role.into())
            .or_insert_with(|| json!({"state":"billed_as","key":baseline}));
    }
}

pub(super) fn maker_identity(canonical: &str) -> Option<(&str, &str)> {
    canonical.split_once('/').filter(|(provider, model)| {
        !provider.starts_with("own-")
            && !provider.is_empty()
            && !model.is_empty()
            && !canonical.chars().any(char::is_whitespace)
    })
}

fn maker_facts(
    store: &CatalogStore,
    source: SourceId,
    provider: &str,
    model: &str,
    at: Timestamp,
    tables: &curate::CurationSet<'_>,
) -> Result<curate::Facts, RouteError> {
    let (found, withheld) = store
        .read_model(source, provider, model, Some(at))
        .map_err(|e| store_error(&e))?;
    let mut facts = if let Some(row) = found.filter(|row| row.is_present()) {
        row.facts
            .into_iter()
            .filter(|(key, _)| !withheld.iter().any(|w| &w.fact_key == key))
            .map(|(key, raw)| {
                let mut value = fact_for_the_wire(&raw);
                name_the_provenance_of_a_pre_0_11_row(&mut value);
                (key.as_str().to_owned(), value)
            })
            .collect()
    } else if let Some(row) =
        curated_in_effect(store, source, provider, model, tables.curated_models, at)?
    {
        row.facts.clone()
    } else {
        return Ok(BTreeMap::new());
    };
    // Apply claims to their maker row, never to the private identity. The
    // caller projects only the model facts that are safe to carry across.
    let withheld: Vec<_> = withheld.iter().map(|row| row.fact_key.as_str()).collect();
    curate::fact_overrides::apply_rows(
        tables.fact_overrides,
        provider,
        model,
        &mut facts,
        None,
        &withheld,
    );
    curate::temperature_ranges::apply(tables.temperature_ranges, provider, &mut facts);
    curate::attachment_limits::apply(tables.attachment_limits, provider, model, &mut facts);
    Ok(facts)
}

fn copy_model_facts(facts: &mut curate::Facts, maker: &curate::Facts, images: bool) {
    for (key, value) in maker {
        if !value.is_null()
            && (key.starts_with("capability.reasoning")
                || matches!(
                    key.as_str(),
                    "capability.preserved_reasoning"
                        | "capability.adaptive_thinking"
                        | "capability.temperature"
                        | "limit.temperature_min"
                        | "limit.temperature_max"
                )
                || (images
                    && (key == "capability.image_formats" || key.starts_with("limit.image_"))))
        {
            facts.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }
}

pub(super) fn row_facts(
    store: &CatalogStore,
    source: SourceId,
    row: &OwnModelEra,
    at: Timestamp,
    tables: &curate::CurationSet<'_>,
) -> Result<curate::Facts, RouteError> {
    if row.removed {
        return Ok(BTreeMap::from([("existence".into(), json!("absent"))]));
    }
    let claims = &row.claims;
    let mut facts = BTreeMap::from([
        ("existence".into(), json!("present")),
        ("provider.name".into(), json!(claims.provider_name)),
        (
            "model.name".into(),
            json!(claims.model_name.as_deref().unwrap_or(&row.model)),
        ),
        ("model.type".into(), json!("chat")),
        ("limit.context".into(), json!(claims.context)),
        (
            "limit.output".into(),
            json!(claims
                .output
                .unwrap_or_else(|| (claims.context / 4).min(8192))),
        ),
        ("capability.tool_call".into(), json!(claims.tool_call)),
        ("wire.family".into(), json!(claims.wire_family)),
    ]);
    if claims.output.is_none() {
        facts.insert("limit.output_is_default".into(), json!(true));
    }
    if let Some(input) = &claims.input {
        facts.insert("capability.input_modalities".into(), json!(input));
    }
    let mut donor = None;
    if let Some(canonical) = &claims.canonical_id {
        facts.insert("model.canonical_id".into(), json!(canonical));
        if let Some((provider, model)) = maker_identity(canonical) {
            let card = maker_facts(store, source, provider, model, at, tables)?;
            let images = claims
                .input
                .as_ref()
                .is_some_and(|input| input.iter().any(|kind| kind == "image"));
            copy_model_facts(&mut facts, &card, images);
            donor = Some((provider, model, card));
        }
        let family = donor
            .as_ref()
            .and_then(|(_, _, card)| card.get("model.family"))
            .and_then(Value::as_str);
        if let Some(lineage) =
            tables
                .model_lineage
                .lookup(canonical, family, Some(canonical), false)
        {
            facts.insert("model.lineage".into(), json!(lineage));
        }
    }
    if claims.costs_nothing {
        facts.insert("billing.costs_nothing".into(), json!(true));
        for key in [INPUT, OUTPUT, CACHE, CACHE_WRITE, REASONING] {
            facts.insert(key.into(), priced(0));
        }
    } else {
        match &claims.price {
            Some(OwnModelPrice::Typed {
                input,
                output,
                cached_input,
                cache_write,
                reasoning,
            }) => {
                facts.insert(INPUT.into(), priced(*input));
                facts.insert(OUTPUT.into(), priced(*output));
                for (key, units) in [
                    (CACHE, cached_input),
                    (CACHE_WRITE, cache_write),
                    (REASONING, reasoning),
                ] {
                    if let Some(units) = units {
                        facts.insert(key.into(), priced(*units));
                    }
                }
            }
            Some(OwnModelPrice::Maker) => {
                if let Some((provider, model, card)) = donor {
                    // Only the base prices, which the person saw and confirmed: a
                    // gateway need not follow its maker's long-context, speed or
                    // time-of-day prices.
                    facts.extend(card.into_iter().filter_map(|(key, mut value)| {
                        if ![INPUT, OUTPUT, CACHE, CACHE_WRITE, REASONING].contains(&key.as_str())
                            || value["state"] != "priced"
                        {
                            return None;
                        }
                        value.as_object_mut()?.remove("inherited_from");
                        Some((key, value))
                    }));
                    facts.insert(
                        "billing.price_from".into(),
                        json!(OwnPriceFrom {
                            provider: provider.into(),
                            model: model.into(),
                            confirmed: true,
                        }),
                    );
                }
            }
            None => {}
        }
    }
    token_fallbacks(&mut facts);
    Ok(facts)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn append<'a>(
    store: &CatalogStore,
    response: &mut CatalogGetResponse,
    source: SourceId,
    request: &CatalogGetRequest,
    when: ReadTime,
    tables: &curate::CurationSet<'_>,
    rows: impl Iterator<Item = &'a OwnModelEra>,
    judgments: Option<&CatalogJudgments>,
) -> Result<(), RouteError> {
    let mut own = curate::response_envelope(
        source,
        when.instant.0,
        response.catalog_version,
        Vec::new(),
        Vec::new(),
    );
    let named = request.model_id.is_some();
    let mut plain = BTreeMap::new();
    for row in rows {
        if row.removed && !request.include_retired {
            if named {
                response.retired.push(fusiform_protocol::RetiredModelWire {
                    model: format!("{}/{}", row.provider, row.model),
                    successor: None,
                    retired_at_ms: row.recorded_at_ms,
                });
            }
            continue;
        }
        let facts = row_facts(store, source, row, when.instant, tables)?;
        let identity = format!("{}/{}", row.provider, row.model);
        if !row.removed {
            own.models.insert(identity, facts);
        } else {
            plain.insert(identity, facts);
        }
    }
    if !own.models.is_empty() {
        let loaded;
        let judgments = if let Some(judgments) = judgments {
            judgments
        } else {
            loaded =
                CatalogJudgments::load(store, request.at_ms, request.fact_prefixes.as_deref())?;
            &loaded
        };
        let (mut quality, _) = local_overrides::overlay(&judgments.published, &judgments.local);
        quality.marks = judgments
            .local
            .marks
            .iter()
            .filter(|row| row.decommissioned)
            .map(|row| (row.model.clone(), row.recorded_at_ms))
            .collect();
        curate::apply_own_quality_scores(&quality, &mut own, request.fact_prefixes.as_ref());
        if let Some(scores) = own.quality_scores.take() {
            if response
                .quality_scores
                .as_ref()
                .is_none_or(|old| old.graded_at_ms < scores.graded_at_ms)
            {
                response.quality_scores = Some(scores);
            }
        }
    }
    for (id, mut facts) in own.models.into_iter().chain(plain) {
        narrow_to_requested(&mut facts, request.fact_prefixes.as_ref());
        if named || !facts.is_empty() {
            response.models.insert(id, facts);
        }
    }
    Ok(())
}

pub(super) fn recognize(store: &CatalogStore, body: &[u8]) -> Result<RecognizeReply, RouteError> {
    let request: RecognizeRequest = parse(body)?;
    if request.own_server || request.ids.is_empty() {
        return Ok(RecognizeReply {
            matches: request.ids.into_iter().map(unrecognized).collect(),
        });
    }
    store
        .with_read_snapshot(|| recognize_from_catalog(store, request))
        .map_err(|e| store_error(&e))?
}

fn recognize_from_catalog(
    store: &CatalogStore,
    request: RecognizeRequest,
) -> Result<RecognizeReply, RouteError> {
    let source = parse_source(None)?;
    let at = read_now(store)?;
    let published =
        crate::curation::PublishedCuration::load(store, None).map_err(RouteError::unavailable)?;
    let tables = published.tables();
    let query = CatalogQuery {
        source,
        at: Some(at),
        uncertainty: false,
        presence: Presence::PresentOnly,
        facts: fusiform_store::serve::FactFilter::All,
    };
    let snapshot = store
        .read_catalog_for_provider(&query, None)
        .map_err(|e| store_error(&e))?;
    let mut makers = BTreeMap::new();
    for row in snapshot.models {
        let provider = row.provider_id.as_str();
        let model = row.model_id.as_str();
        let canonical = format!("{provider}/{model}");
        let facts: curate::Facts = row
            .facts
            .into_iter()
            .map(|(key, raw)| {
                let mut value = fact_for_the_wire(&raw);
                name_the_provenance_of_a_pre_0_11_row(&mut value);
                (key.as_str().to_string(), value)
            })
            .collect();
        if is_maker(provider, &canonical, &facts, &tables) {
            makers.insert(canonical, facts);
        }
    }
    for ((provider, model), row) in &tables.curated_models.models {
        let canonical = format!("{provider}/{model}");
        if !makers.contains_key(&canonical)
            && is_maker(provider, &canonical, &row.facts, &tables)
            && curated_in_effect(store, source, provider, model, tables.curated_models, at)?
                .is_some()
        {
            makers.insert(canonical, row.facts.clone());
        }
    }
    // The offered facts are the ones the maker's row serves, corrections included.
    let candidate_for = |canonical: &str| -> Result<RecognitionCandidate, RouteError> {
        let (provider, model) =
            maker_identity(canonical).expect("a maker row is keyed provider/model");
        let facts = maker_facts(store, source, provider, model, at, &tables)?;
        Ok(candidate(canonical, &facts))
    };
    let matches = request
        .ids
        .into_iter()
        .map(|id| {
            let mut exact = makers.iter().filter(|(canonical, _)| {
                canonical.as_str() == id
                    || canonical
                        .split_once('/')
                        .is_some_and(|(_, model)| model == id)
            });
            let exact_match = makers
                .get_key_value(&id)
                .or_else(|| exactly_one(&mut exact));
            let normalized = normalize(&id);
            let mut similar = makers.iter().filter(|(canonical, _)| {
                !normalized.is_empty() && normalize(canonical) == normalized
            });
            let (kind, row) = if let Some(row) = exact_match {
                (RecognitionKind::Exact, row)
            } else if let Some(row) = exactly_one(&mut similar) {
                (RecognitionKind::Similar, row)
            } else {
                return Ok(unrecognized(id));
            };
            Ok(Recognition {
                id,
                kind,
                candidate: Some(candidate_for(row.0)?),
            })
        })
        .collect::<Result<_, RouteError>>()?;
    Ok(RecognizeReply { matches })
}

fn is_maker(
    provider: &str,
    canonical: &str,
    facts: &curate::Facts,
    tables: &curate::CurationSet<'_>,
) -> bool {
    !provider.starts_with("own-")
        && facts
            .get("model.canonical_id")
            .and_then(Value::as_str)
            .map_or_else(
                || tables.creators.values().any(|maker| maker == provider),
                |id| id == canonical,
            )
}

fn exactly_one<T>(mut matches: impl Iterator<Item = T>) -> Option<T> {
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

fn normalize(id: &str) -> String {
    id.split_once('/')
        .map_or(id, |(_, model)| model)
        .chars()
        .filter(|ch| ch.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn unrecognized(id: String) -> Recognition {
    Recognition {
        id,
        kind: RecognitionKind::None,
        candidate: None,
    }
}

fn candidate(canonical: &str, facts: &curate::Facts) -> RecognitionCandidate {
    let value = |key| facts.get(key);
    let rate = |key| value(key).filter(|v| v["state"] == "priced").cloned();
    let price = RecognitionPrice {
        input: rate(INPUT),
        output: rate(OUTPUT),
        cached_input: rate(CACHE),
    };
    RecognitionCandidate {
        canonical_id: canonical.into(),
        name: value("model.name")
            .and_then(Value::as_str)
            .unwrap_or_else(|| canonical.split_once('/').unwrap().1)
            .to_owned(),
        context: value("limit.context").and_then(Value::as_u64),
        output: value("limit.output").and_then(Value::as_u64),
        tool_call: value("capability.tool_call").and_then(Value::as_bool),
        input: value("capability.input_modalities")
            .and_then(|v| serde_json::from_value(v.clone()).ok()),
        price: (price.input.is_some() || price.output.is_some() || price.cached_input.is_some())
            .then_some(price),
    }
}
