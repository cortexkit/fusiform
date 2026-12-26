use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use fusiform_curate as curate;
use fusiform_release::{ReceivedCuration, VendorDocument};
use fusiform_store::{ImportedTables, CURATED_MODELS_FILE, CURATED_MODEL_UNREADABLE};
use serde_json::{json, Value};

type Documents = BTreeMap<String, Value>;
type RetiredAliases = BTreeMap<(String, String), curate::aliases::RetiredAlias>;
const PLANE_FACT_OVERRIDES: &str = "plane-fact-overrides";
/// The signed list of curated rows on hold, with its own dates. A hold ends a
/// row's era like a deletion does, so the eras can't tell the two apart.
const CURATED_HOLDS: &str = "curated-holds";

#[cfg(test)]
thread_local! {
    static PUBLISHED_LOAD_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    // Tests that count cache hits need their own slot, since other tests open stores too.
    static TEST_CACHE: std::cell::Cell<Option<ParsedCurationCache>> = const { std::cell::Cell::new(None) };
}

type ParsedCurationCache = Mutex<Option<((u64, i64), Arc<PublishedCuration>)>>;
static CURRENT_CURATION: ParsedCurationCache = Mutex::new(None);

#[derive(Default)]
pub(crate) struct PublishedCuration {
    aliases: curate::aliases::Aliases,
    retired_aliases: RetiredAliases,
    attachment_limits: curate::attachment_limits::Sources,
    billing_planes: curate::billing_planes::Planes,
    cache_lifetimes: curate::cache_lifetimes::Rules,
    canonical_links: curate::canonical_links::CanonicalLinks,
    creators: curate::creators::Creators,
    curated_models: curate::curated_models::Table,
    fact_overrides: curate::fact_overrides::FactOverrides,
    input_audio: curate::input_audio::InputAudioSources,
    login_methods: curate::login_methods::Rows,
    model_lineage: curate::model_lineage::ModelLineage,
    speed_twins: curate::speed_twins::SpeedTwins,
    temperature_ranges: curate::temperature_ranges::Ranges,
    time_windows: Vec<fusiform_protocol::TimeWindowWire>,
    wire_corrections: curate::wire_corrections::WireCorrections,
    wire_families: curate::wire_families::Families,
}

impl PublishedCuration {
    /// Prepared history already has the model's dated claims. The only extra
    /// input is an alias that can explain why the dated read has no coverage.
    pub(crate) fn for_history(
        store: &fusiform_store::CatalogStore,
        at: i64,
        alias_candidate: Option<(String, String)>,
    ) -> Result<Self, String> {
        let mut out = Self::default();
        if let Some(identity) = alias_candidate {
            if let Some((doc, recorded_at)) = store
                .store_document_record_at("model-aliases", at)
                .map_err(|e| e.to_string())?
            {
                let (mut aliases, _) = load_aliases(&doc, || Ok(recorded_at))?;
                if let Some(alias) = aliases.remove(&identity) {
                    out.aliases.insert(identity, alias);
                }
            }
        }
        Ok(out)
    }

    pub(crate) fn current_speed_twins(
        store: &fusiform_store::CatalogStore,
    ) -> Result<curate::speed_twins::SpeedTwins, String> {
        let doc = store
            .store_document_at("speed-twins", i64::MAX)
            .map_err(|err| err.to_string())?;
        doc.map_or_else(
            || Ok(curate::speed_twins::SpeedTwins::new()),
            |doc| {
                accepted(
                    "speed-twins",
                    curate::speed_twins::load_reporting_rejects(&doc),
                )
            },
        )
    }

    pub(crate) fn load(
        store: &fusiform_store::CatalogStore,
        at: Option<i64>,
    ) -> Result<Arc<Self>, String> {
        if at.is_some() {
            return Self::parse(store, at).map(Arc::new);
        }
        #[cfg(test)]
        if let Some(result) = TEST_CACHE.with(|slot| {
            let cache = slot.take()?;
            let result = Self::load_current(store, &cache);
            slot.set(Some(cache));
            Some(result)
        }) {
            return result;
        }
        Self::load_current(store, &CURRENT_CURATION)
    }

    fn load_current(
        store: &fusiform_store::CatalogStore,
        cache: &ParsedCurationCache,
    ) -> Result<Arc<Self>, String> {
        // The version and documents must come from the same committed release.
        store
            .with_read_snapshot(|| {
                let version = store.catalog_version().map_err(|err| err.to_string())?;
                let key = (store.instance_id(), version);
                let mut slot = cache.lock().unwrap_or_else(|err| err.into_inner());
                if let Some((_, parsed)) = slot.as_ref().filter(|(cached, _)| *cached == key) {
                    return Ok(parsed.clone());
                }
                let parsed = Arc::new(Self::parse(store, None)?);
                *slot = Some((key, parsed.clone()));
                Ok(parsed)
            })
            .map_err(|err| err.to_string())?
    }

    fn parse(store: &fusiform_store::CatalogStore, at: Option<i64>) -> Result<Self, String> {
        #[cfg(test)]
        PUBLISHED_LOAD_COUNT.with(|count| count.set(count.get() + 1));
        let docs = store
            .store_documents_at(at)
            .map_err(|err| err.to_string())?;
        fn load<T: Default>(
            docs: &BTreeMap<String, String>,
            name: &str,
            f: impl FnOnce(&str) -> (T, Vec<String>),
        ) -> Result<T, String> {
            docs.get(name)
                .map_or_else(|| Ok(T::default()), |doc| accepted(name, f(doc)))
        }
        let current = at.is_none();
        let at = at.unwrap_or(i64::MAX);
        let mut curated_models = curate::curated_models::Table::default();
        for era in store
            .curated_models_at(at, None)
            .map_err(|err| err.to_string())?
        {
            let key = (era.provider_id, era.model_id);
            if let Some(row) = era.claim {
                curated_models
                    .models
                    .insert(key, crate::curated_models::from_store(row));
            } else if era.tombstone_reason.as_deref() == Some(CURATED_MODEL_UNREADABLE) {
                curated_models.held.insert(
                    key.clone(),
                    curate::curated_models::HeldModel {
                        provider_id: key.0,
                        model_id: key.1,
                        held_since_ms: era.boundary_at_ms,
                        reason: CURATED_MODEL_UNREADABLE.into(),
                    },
                );
            }
        }
        // A hold ends the row's era, so a row in force is offered again. A build from
        // before this list can have ended the hold without taking it off the list.
        let holds = load(&docs, CURATED_HOLDS, load_holds)?.into_iter();
        curated_models
            .held
            .extend(holds.filter(|(key, _)| !curated_models.models.contains_key(key)));
        let wire_corrections = load(
            &docs,
            "wire-corrections",
            curate::wire_corrections::load_stored_reporting_rejects,
        )?;
        // Dated reads have no sign-in rules. Checking them there could refuse a read
        // over two documents that were never published together: a curated row can
        // start before the release that brought it.
        let login_methods = if current {
            load(&docs, "login-methods", |doc| {
                // The publisher checked these identities against its catalog. A
                // later withdrawal must not invalidate a signed document on reload.
                curate::login_methods::load_where(doc, &curated_models.models, |_, _| true)
            })?
        } else {
            Default::default()
        };
        let (aliases, retired_aliases) = if let Some(doc) = docs.get("model-aliases") {
            load_aliases(doc, || {
                store
                    .store_document_record_at("model-aliases", at)
                    .map_err(|error| error.to_string())?
                    .map(|(_, at)| at)
                    .ok_or_else(|| "stored aliases have no publication boundary".into())
            })?
        } else {
            Default::default()
        };
        let billing_planes = load(
            &docs,
            "billing-planes",
            curate::billing_planes::load_reporting_rejects,
        )?;
        let mut fact_overrides =
            crate::fact_overrides::at(store, at, None).map_err(|err| err.to_string())?;
        if current {
            let scoped: curate::fact_overrides::FactOverrides =
                load(&docs, PLANE_FACT_OVERRIDES, |doc| {
                    curate::fact_overrides::load_with_planes(doc, &billing_planes)
                })?;
            fact_overrides.extend(
                scoped
                    .into_iter()
                    .filter(|(_, row)| row.auth_method.is_some()),
            );
        }
        Ok(Self {
            aliases,
            retired_aliases,
            attachment_limits: load(
                &docs,
                "attachment-limits",
                curate::attachment_limits::load_stored,
            )?,
            billing_planes,
            cache_lifetimes: crate::cache_lifetimes::at(store, at, None)
                .map_err(|err| err.to_string())?,
            canonical_links: load(
                &docs,
                "canonical-links",
                curate::canonical_links::load_reporting_rejects,
            )?,
            creators: load(&docs, "model-creators", curate::creators::parse_document)?,
            curated_models,
            fact_overrides,
            input_audio: load(
                &docs,
                "input-audio-per-token",
                curate::input_audio::load_reporting_rejects,
            )?,
            login_methods,
            model_lineage: load(
                &docs,
                "model-lineage",
                curate::model_lineage::load_reporting_rejects,
            )?,
            speed_twins: load(
                &docs,
                "speed-twins",
                curate::speed_twins::load_reporting_rejects,
            )?,
            temperature_ranges: load(
                &docs,
                "temperature-ranges",
                curate::temperature_ranges::load_reporting_rejects,
            )?,
            // The newest document on every read, current or dated: its entries'
            // own start dates, not the publication date, decide what a read
            // at an instant sees.
            time_windows: crate::time_windows::load(store).map_err(|err| err.to_string())?,
            wire_corrections,
            wire_families: load(
                &docs,
                "wire-families",
                curate::wire_families::load_reporting_rejects,
            )?,
        })
    }

    pub(crate) fn tables(&self) -> curate::CurationSet<'_> {
        curate::CurationSet {
            aliases: &self.aliases,
            retired_aliases: &self.retired_aliases,
            attachment_limits: &self.attachment_limits,
            billing_planes: &self.billing_planes,
            cache_lifetimes: &self.cache_lifetimes,
            canonical_links: &self.canonical_links,
            creators: &self.creators,
            curated_models: &self.curated_models,
            fact_overrides: &self.fact_overrides,
            input_audio: &self.input_audio,
            login_methods: &self.login_methods,
            model_lineage: &self.model_lineage,
            speed_twins: &self.speed_twins,
            // Store reads select the rule from its publication history.
            fireworks_rule: None,
            temperature_ranges: &self.temperature_ranges,
            time_windows: &self.time_windows,
            wire_corrections: &self.wire_corrections,
            wire_families: &self.wire_families,
        }
    }
}

fn load_aliases(
    doc: &str,
    recorded_at: impl FnOnce() -> Result<i64, String>,
) -> Result<(curate::aliases::Aliases, RetiredAliases), String> {
    // Older consumers kept legacy alias documents verbatim. Filter unsupported
    // rows on read until a verified release replaces the stored alias document.
    let raw = serde_json::from_str(doc).map_err(|error| format!("model-aliases: {error}"))?;
    let projected =
        fusiform_release::validate_received(&Documents::from([("model-aliases".into(), raw)]))?;
    let doc = projected.documents["model-aliases"].to_string();
    let aliases = accepted(
        "model-aliases",
        curate::aliases::load_reporting_rejects(&doc),
    )?;
    let mut retired = curate::aliases::load_retired(&doc);
    if !projected.retired_aliases.is_empty() {
        let at = recorded_at()?;
        retired.extend(
            projected
                .retired_aliases
                .into_iter()
                .map(|(provider, model)| {
                    (
                        (provider.clone(), model.clone()),
                        curate::aliases::RetiredAlias {
                            provider_id: provider,
                            model_id: model,
                            retired_at_ms: at,
                            reason: CURATED_MODEL_UNREADABLE.into(),
                            successor: None,
                            successor_source_ref: None,
                        },
                    )
                }),
        );
    }
    Ok((aliases, retired))
}

fn document_kind(name: &str) -> Result<VendorDocument, String> {
    VendorDocument::from_name(name)
        .ok_or_else(|| format!("unrecognized published vendor document {name:?}"))
}

fn accepted<T>(document: &str, (rows, rejects): (T, Vec<String>)) -> Result<T, String> {
    if rejects.is_empty() {
        Ok(rows)
    } else {
        Err(format!("{document}: {}", rejects.join("; ")))
    }
}

fn curated(value: &Value) -> Result<curate::curated_models::Table, String> {
    accepted(
        "curated-models",
        curate::curated_models::load_table_reporting_rejects(&value.to_string()),
    )
}

fn dedicated_table(document: VendorDocument) -> Option<&'static str> {
    match document {
        VendorDocument::CuratedModels => Some("curated_model_era"),
        VendorDocument::FactOverrides => Some("fact_override_era"),
        VendorDocument::PlanPrices => Some("plan_price_era"),
        VendorDocument::CacheLifetimes => Some("cache_lifetime_era"),
        _ => None,
    }
}

pub(crate) fn received_document_rows(
    out: &mut ImportedTables,
    previous: Option<&ReceivedCuration>,
    current: &ReceivedCuration,
    at: i64,
) -> Result<(), String> {
    let old_docs = previous.map(|before| &before.set.vendor_facts);
    let docs = &current.set.vendor_facts;
    document_rows(out, old_docs, docs, at)?;

    let empty = BTreeSet::new();
    let old_aliases = previous.map_or(&empty, |before| &before.retired_aliases);
    let aliases = &current.retired_aliases;
    if aliases != old_aliases
        || (!aliases.is_empty()
            && old_docs.and_then(|d| d.get("model-aliases")) != docs.get("model-aliases"))
    {
        let mut doc = docs.get("model-aliases").cloned();
        if let Some(doc) = &mut doc {
            if doc.get("retired").is_none() {
                doc["retired"] = json!([]);
            }
            let retired = doc["retired"]
                .as_array_mut()
                .expect("validated retired alias array");
            for (provider, model) in aliases {
                retired.push(json!({"provider_id":provider,"model_id":model,
                    "retired_at_ms":at,"reason":CURATED_MODEL_UNREADABLE}));
            }
        }
        let rows = out.entry("store_document_era".into()).or_default();
        rows.retain(|row| row["document"] != "model-aliases");
        rows.push(json!({"document":"model-aliases","document_json":doc.map(|doc| doc.to_string()),"recorded_at_ms":at})
            .as_object().unwrap().clone());
    }

    let before = previous.map_or(&empty, |before| &before.retired_models);
    for (provider, model) in current.retired_models.difference(before) {
        let rows = out.entry("curated_model_era".into()).or_default();
        rows.retain(|row| row["provider_id"] != *provider || row["model_id"] != *model);
        rows.push(
            json!({"provider_id":provider,"model_id":model,"boundary_at_ms":at,
            "source_ref":CURATED_MODELS_FILE,"established_at_ms":at,
            "tombstone_reason":CURATED_MODEL_UNREADABLE})
            .as_object()
            .unwrap()
            .clone(),
        );
    }
    Ok(())
}

/// The entries that this curation holds, or null if there are none.
pub(crate) fn curated_holds(curation: &ReceivedCuration) -> Value {
    curation
        .set
        .vendor_facts
        .get("curated-models")
        .map(|doc| &doc["held"])
        .filter(|held| held.as_array().is_some_and(|rows| !rows.is_empty()))
        .cloned()
        .unwrap_or_default()
}

pub(crate) fn record_curated_holds(out: &mut ImportedTables, holds: &Value, at: i64) {
    let doc = (!holds.is_null()).then(|| holds.to_string());
    let row = json!({"document":CURATED_HOLDS,"document_json":doc,"recorded_at_ms":at});
    out.entry("store_document_era".into())
        .or_default()
        .push(row.as_object().unwrap().clone());
}

/// The recorded hold list, null if there is none. It can be missing although
/// the store applied a hold, because builds before this list didn't record one.
pub(crate) fn recorded_curated_holds(
    store: &fusiform_store::CatalogStore,
) -> Result<Value, String> {
    store
        .store_document_at(CURATED_HOLDS, i64::MAX)
        .map_err(|error| error.to_string())?
        .map_or(Ok(Value::Null), |doc| {
            serde_json::from_str(&doc).map_err(|error| format!("{CURATED_HOLDS}: {error}"))
        })
}

/// Whether a replay that deletes the later curation rows can also delete some
/// of the recorded hold list.
pub(crate) fn has_curated_holds_history(
    store: &fusiform_store::CatalogStore,
) -> Result<bool, String> {
    store
        .store_document_boundaries(CURATED_HOLDS)
        .map(|dates| !dates.is_empty())
        .map_err(|error| error.to_string())
}

pub(crate) fn holds_provider(
    store: &fusiform_store::CatalogStore,
    provider: &str,
) -> Result<bool, String> {
    let holds = recorded_curated_holds(store)?;
    let mut rows = holds.as_array().into_iter().flatten();
    Ok(rows.any(|row| row["provider_id"] == provider))
}

fn load_holds(doc: &str) -> (curate::curated_models::HeldModels, Vec<String>) {
    match serde_json::from_str::<Vec<curate::curated_models::HeldModel>>(doc) {
        Ok(rows) => {
            let rows = rows
                .into_iter()
                .map(|row| ((row.provider_id.clone(), row.model_id.clone()), row));
            (rows.collect(), Vec::new())
        }
        Err(error) => (BTreeMap::new(), vec![error.to_string()]),
    }
}

pub(crate) fn document_rows(
    out: &mut ImportedTables,
    old: Option<&Documents>,
    current: &Documents,
    at: i64,
) -> Result<(), String> {
    let names: BTreeSet<_> = old
        .into_iter()
        .flat_map(|doc| doc.keys())
        .chain(current.keys())
        .collect();
    for name in names {
        let previous = old.and_then(|docs| docs.get(name));
        let next = current.get(name);
        if previous == next {
            continue;
        }
        if name == "plan-prices" {
            plan_price_changes(out, previous, next, at, old.is_some())?;
            continue;
        }
        if name == "fact-overrides" {
            // The v14 CHECK reserves "fact-overrides" for fact_override_era.
            // Store only its current plane claims under a separate internal key.
            let before = override_document(previous, true);
            let after = override_document(next, true);
            if before != after {
                let row = json!({"document":PLANE_FACT_OVERRIDES,"document_json":after.as_ref().map(Value::to_string),"recorded_at_ms":at});
                out.entry("store_document_era".to_owned())
                    .or_default()
                    .push(row.as_object().unwrap().clone());
            }
        }
        if let Some(table) = dedicated_table(document_kind(name)?) {
            // The imported base already contains the original dedicated eras.
            let previous_rows = changeable_claims(name, previous)?;
            let next_rows = changeable_claims(name, next)?;
            let keys: BTreeSet<_> = previous_rows.keys().chain(next_rows.keys()).collect();
            for key in keys {
                let previous = previous_rows.get(key);
                let next = next_rows.get(key);
                if previous == next {
                    continue;
                }
                let mut row = if let Some(next) = next {
                    next.clone()
                } else {
                    tombstone(table, previous.unwrap())
                };
                if old.is_none() {
                    continue;
                }
                let rows = out.entry(table.to_owned()).or_default();
                if table == "cache_lifetime_era" {
                    row["recorded_at_ms"] = json!(at);
                }
                if let Some(start) = next
                    .filter(|_| previous.is_none())
                    .and_then(documented_start)
                    .filter(|start| *start < at)
                {
                    row["boundary_at_ms"] = json!(start);
                    rows.push(row.as_object().unwrap().clone());
                }
                row["boundary_at_ms"] = json!(at);
                rows.push(row.as_object().unwrap().clone());
            }
        } else {
            let row = json!({"document":name,"document_json":next.map(Value::to_string),"recorded_at_ms":at});
            out.entry("store_document_era".to_owned())
                .or_default()
                .push(row.as_object().unwrap().clone());
        }
    }
    Ok(())
}

type Claims = BTreeMap<(String, String, String), Value>;

/// The vendor's own start date for a claim that a release brings for the first
/// time, where the claim has one: the announcement of a model that isn't open
/// yet, or a cache-lifetime rule's `effective_at_ms`. Usage before the release
/// needs these prices too. Every other claim starts at its release. The claim
/// is repeated at the release, so that an earlier withdrawal can't outlast it.
fn documented_start(row: &Value) -> Option<i64> {
    let parse = |column: &str| serde_json::from_str::<Value>(row[column].as_str()?).ok();
    if let Some(rule) = parse("rule_json") {
        return rule["effective_at_ms"].as_i64();
    }
    (parse("facts_json")?["model.status"] == "announced")
        .then(|| row["established_at_ms"].as_i64())
        .flatten()
}

fn override_document(doc: Option<&Value>, scoped: bool) -> Option<Value> {
    let doc = doc?;
    let Some(rows) = doc["overrides"].as_array() else {
        return (!scoped).then(|| doc.clone());
    };
    let rows: Vec<_> = rows
        .iter()
        .filter(|row| row["auth_method"].is_null() != scoped)
        .collect();
    (!scoped || !rows.is_empty()).then(|| json!({"overrides": rows}))
}

fn changeable_claims(name: &str, doc: Option<&Value>) -> Result<Claims, String> {
    let Some(doc) = doc else {
        return Ok(BTreeMap::new());
    };
    let text = doc.to_string();
    let empty = String::new;
    let rows = match name {
        "curated-models" => {
            let table = curated(doc)?;
            table.models.iter().filter(|(key, _)| table.is_active(key)).map(|((p, m), row)| {
                ((p.clone(), m.clone(), empty()), json!({"provider_id":p,"model_id":m,"facts_json":json!(row.facts).to_string(),
                    "auth_methods_json":json!(row.auth_methods).to_string(),"source_ref":row.source_ref,"established_by":row.established_by,
                    "established_at_ms":row.established_at_ms,"review_by_ms":row.review_by_ms}))
            }).collect()
        }
        "fact-overrides" => accepted(name, curate::fact_overrides::load_reporting_rejects(&override_document(Some(doc), false).unwrap().to_string()))?.into_iter().map(|((p, m, fact, _), row)| {
            let value = json!({"provider_id":p,"model_id":m,"fact_key":fact,"value_json":row.value.to_string(),
                "replaces_json":(!row.replaces.is_null()).then(|| row.replaces.to_string()),"reason":row.reason,
                "source_ref":row.source_ref,"quote":row.quote,"notes":row.notes,"established_by":row.established_by,
                "established_at_ms":row.established_at_ms,"review_by_ms":row.review_by_ms});
            ((p, m, fact), value)
        }).collect(),
        "cache-lifetimes" => accepted(name, curate::cache_lifetimes::load_reporting_rejects(&text))?.into_iter().map(|((p, m), row)| {
            let value = json!({"provider_id":p,"model_id":m,"rule_json":json!(row).to_string()});
            ((p,m,empty()), value)
        }).collect(),
        _ => unreachable!("document has no dedicated era table"),
    };
    Ok(rows)
}

type Plans = BTreeMap<(String, String), BTreeMap<i64, Value>>;

fn plan_price_claims(doc: Option<&Value>) -> Result<Plans, String> {
    let mut plans = Plans::new();
    let Some(doc) = doc else { return Ok(plans) };
    let prices = accepted(
        "plan-prices",
        fusiform_curate::plan_prices::load_stored_reporting_rejects(&doc.to_string()),
    )?;
    for (plan, row) in prices.iter().zip(crate::plan_prices::store_rows(&prices)) {
        let key = (row.provider_id.clone(), row.tier.clone());
        let mut value = json!({"provider_id":row.provider_id,"tier":row.tier,"minor_units":row.minor_units,"exponent":row.exponent,
            "currency":row.currency,"period":row.period,"boundary_kind":"asserted","boundary_at_ms":row.boundary_at_ms,"established_by":row.established_by,
            "established_at_ms":row.established_at_ms,"review_by_ms":row.review_by_ms,"source_ref":row.source_ref,"refusal_reason":row.refusal_reason,
            "quota_value_json":plan.quota_value.as_ref().map(|v| json!(v).to_string()),
            "service_tiers_json":crate::plan_prices::service_tiers_json(plan),
            "concurrency_json":plan.concurrency.as_ref().map(|v| json!(v).to_string())});
        if let Some(name) = row.name {
            value["name"] = json!(name);
        }
        plans
            .entry(key)
            .or_default()
            .insert(row.boundary_at_ms, value);
    }
    Ok(plans)
}

#[cfg(feature = "test-support")]
pub(super) fn snapshot_plan_price_rows(
    out: &mut ImportedTables,
    document: &Value,
    capture: i64,
) -> Result<(), String> {
    let rows = out.entry("plan_price_era".into()).or_default();
    for claims in plan_price_claims(Some(document))?.into_values() {
        // The fixture snapshot has no rename history. Keep older prices but
        // introduce the name at capture, without advancing any future price era.
        let current = claims
            .range(..=capture)
            .next_back()
            .filter(|(at, row)| **at < capture && row.get("name").is_some())
            .map(|(_, row)| row.clone());
        for (at, row) in claims {
            let mut row = row.as_object().unwrap().clone();
            if at < capture {
                row.remove("name");
            }
            rows.push(row);
        }
        if let Some(mut row) = current {
            row["boundary_at_ms"] = json!(capture);
            rows.push(row.as_object().unwrap().clone());
        }
    }
    Ok(())
}

fn plan_price_changes(
    out: &mut ImportedTables,
    previous: Option<&Value>,
    next: Option<&Value>,
    at: i64,
    has_previous_release: bool,
) -> Result<(), String> {
    let old = plan_price_claims(previous)?;
    let new = plan_price_claims(next)?;
    let mut emit = |row: Value| {
        out.entry("plan_price_era".to_owned())
            .or_default()
            .push(row.as_object().unwrap().clone());
    };
    for (key, next) in &new {
        let previous = old.get(key);
        let old_latest = previous.and_then(BTreeMap::last_key_value);
        let (&latest, latest_row) = next
            .last_key_value()
            .expect("plan has at least one boundary");
        let mut reassert_latest = old_latest.is_some_and(|(&old_at, _)| old_at > latest);
        for (&boundary, row) in next {
            if previous.and_then(|p| p.get(&boundary)) == Some(row) {
                continue;
            }
            let mut row = row.clone();
            if boundary == latest
                && old_latest.is_some_and(|(&old_at, old_row)| {
                    // Metadata on the current claim takes effect at publication.
                    // A distinct added boundary stays effective at the vendor date.
                    (boundary == old_at || (boundary > old_at && !next.contains_key(&old_at)))
                        && [
                            "minor_units",
                            "exponent",
                            "currency",
                            "period",
                            "refusal_reason",
                        ]
                        .iter()
                        .all(|&field| old_row[field] == row[field])
                })
            {
                row["boundary_at_ms"] = json!(at);
                reassert_latest = false;
            } else if has_previous_release && boundary == latest && boundary < at {
                // Release 1 keeps the vendor boundaries already in the history
                // imported from the first computer's models.dev store. Only later releases
                // can restore a claim that an earlier signed release withdrew or
                // replaced at its publication time.
                reassert_latest = true;
            }
            emit(row);
        }
        if reassert_latest {
            // Reassert the current claim at publication so it wins going
            // forward without erasing the intervening history.
            let mut replacement = latest_row.clone();
            replacement["boundary_at_ms"] = json!(at);
            emit(replacement);
        }
    }
    for (key, previous) in &old {
        if !new.contains_key(key) {
            let (_, latest) = previous
                .last_key_value()
                .expect("plan has at least one boundary");
            let mut withdrawn = tombstone("plan_price_era", latest);
            withdrawn["boundary_at_ms"] = json!(at);
            emit(withdrawn);
        }
    }
    Ok(())
}

fn tombstone(table: &str, previous: &Value) -> Value {
    let mut row = previous.clone();
    let clear: &[&str] = match table {
        "fact_override_era" => &[
            "value_json",
            "replaces_json",
            "reason",
            "quote",
            "notes",
            "review_by_ms",
        ],
        "curated_model_era" => &["facts_json", "auth_methods_json", "review_by_ms"],
        "cache_lifetime_era" => &["rule_json"],
        "plan_price_era" => &[
            "minor_units",
            "exponent",
            "currency",
            "period",
            "quota_value_json",
            "service_tiers_json",
            "concurrency_json",
        ],
        _ => unreachable!("document has no dedicated era table"),
    };
    for &column in clear {
        row[column] = Value::Null;
    }
    if table == "plan_price_era" {
        row.as_object_mut()
            .expect("plan row is an object")
            .remove("name");
        row["refusal_reason"] = json!(fusiform_store::UNCURATED);
    }
    if matches!(table, "fact_override_era" | "curated_model_era") {
        row["tombstone_reason"] = json!("withdrawn by published curation");
    }
    row
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
    use fusiform_release::{validate_published, validate_received, Upstream};
    use fusiform_store::{CatalogStore, ReleaseArrival, StoreRelease};

    #[test]
    fn published_scoped_fact_overrides_are_current_documents_until_withdrawn() {
        let bundled: Value =
            serde_json::from_str(include_str!("../../data/fact-overrides.json")).unwrap();
        let row = bundled["overrides"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["model_id"] == "gpt-6.3-astra" && row["auth_method"] == "chatgpt")
            .unwrap();
        let planes = serde_json::from_str(include_str!("../../data/billing-planes.json")).unwrap();
        let initial = Documents::from([
            ("billing-planes".into(), planes),
            ("fact-overrides".into(), json!({"overrides": [row]})),
        ]);
        let mut withdrawn = initial.clone();
        withdrawn.remove("fact-overrides");
        let dir = tempfile::tempdir().unwrap();
        let store = CatalogStore::open_for_store(&StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: "default".into(),
            isolation: Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: dir.path().join("store.db").to_str().unwrap().into(),
            },
        })
        .unwrap();
        let mut before = None;
        for (release, at, docs) in [(1, 2000, initial), (2, 3000, withdrawn)] {
            let raw = json!({"version":1,"approved_at_ms":null,"approved_drafts":[],
                "grades":{},"effort_grades":{},"kind_grades":{},"workload_efforts":{},
                "decommissioned":{},"vendor_facts":docs});
            let current = fusiform_release::project_received_curation(&raw, |_| true).unwrap();
            let mut rows = ImportedTables::new();
            received_document_rows(&mut rows, before.as_ref(), &current, at).unwrap();
            assert!(!rows.contains_key("fact_override_era"));
            let empty = ImportedTables::new();
            store
                .apply_store_releases(
                    (release == 1).then_some(&empty),
                    &[ReleaseArrival {
                        published_at_ms: at,
                        release: StoreRelease {
                            release,
                            state_hash: "a".repeat(64),
                            curation_hash: "b".repeat(64),
                            applied_at_ms: at,
                        },
                        rows,
                        upstream: None,
                    }],
                )
                .unwrap();
            let latest = PublishedCuration::load(&store, None).unwrap();
            assert_eq!(latest.fact_overrides.len(), usize::from(release == 1));
            assert!(PublishedCuration::load(&store, Some(at))
                .unwrap()
                .fact_overrides
                .is_empty());
            before = Some(current);
        }
    }

    #[test]
    fn a_published_announced_row_answers_from_its_announcement() {
        const DAY: i64 = 86_400_000;
        const ANNOUNCED: i64 = 1_797_897_600_000;
        let bundled = crate::curated_models::document_with_retired_test_models();
        let flash = bundled["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["model_id"] == "kimi-k3.2-flash")
            .unwrap();
        let mut open = flash.clone();
        open["model_id"] = json!("open-model");
        open["facts"]
            .as_object_mut()
            .unwrap()
            .remove("model.status");
        let docs = |rows: &[&Value]| {
            Documents::from([(
                "curated-models".into(),
                json!({"schema":"curated-models/v1", "models":rows}),
            )])
        };
        let dir = tempfile::tempdir().unwrap();
        let store = CatalogStore::open_for_store(&StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: "default".into(),
            isolation: Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: dir.path().join("store.db").to_str().unwrap().into(),
            },
        })
        .unwrap();
        // Listed, withdrawn, and listed again, as while models.dev has it.
        let releases = [
            (1, ANNOUNCED - DAY, docs(&[])),
            (2, ANNOUNCED + DAY, docs(&[flash, &open])),
            (3, ANNOUNCED + 2 * DAY, docs(&[&open])),
            (4, ANNOUNCED + 3 * DAY, docs(&[flash, &open])),
        ];
        let mut before = None;
        for (release, at, docs) in &releases {
            let mut rows = ImportedTables::new();
            document_rows(&mut rows, before, docs, *at).unwrap();
            store
                .apply_store_releases(
                    (*release == 1).then_some(&ImportedTables::new()),
                    &[ReleaseArrival {
                        published_at_ms: *at,
                        release: StoreRelease {
                            release: *release,
                            state_hash: "a".repeat(64),
                            curation_hash: "b".repeat(64),
                            applied_at_ms: *at,
                        },
                        rows,
                        upstream: None,
                    }],
                )
                .unwrap();
            before = Some(docs);
        }
        let served = |model: &str, at: i64| {
            store
                .curated_models_at(at, Some("moonshotai"))
                .unwrap()
                .into_iter()
                .any(|era| era.model_id == model && era.claim.is_some())
        };
        for (at, announced, open) in [
            (ANNOUNCED - 1, false, false),
            (ANNOUNCED, true, false),
            (ANNOUNCED + DAY - 1, true, false),
            (ANNOUNCED + DAY, true, true),
            (ANNOUNCED + 2 * DAY, false, true),
            (ANNOUNCED + 3 * DAY, true, true),
        ] {
            assert_eq!(served("kimi-k3.2-flash", at), announced, "announced, {at}");
            assert_eq!(served("open-model", at), open, "open, {at}");
        }
    }

    /// The curated row starts at its announcement, while the sign-in rule for the
    /// same model was still published. No release ever had both.
    #[test]
    fn a_dated_read_does_not_check_sign_in_rules() {
        const DAY: i64 = 86_400_000;
        const ANNOUNCED: i64 = 1_797_897_600_000;
        let bundled = crate::curated_models::document_with_retired_test_models();
        let flash = bundled["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["model_id"] == "kimi-k3.2-flash")
            .unwrap();
        let login = Documents::from([(
            "login-methods".into(),
            json!({"schema":"login-methods/v1", "models":[{
                "provider_id":"moonshotai", "model_id":"kimi-k3.2-flash",
                "auth_methods":["apikey"], "source_ref":"https://example.test/login",
                "quote":"Synthetic listing", "established_at_ms":1, "review_by_ms":1 + 60 * DAY,
            }]}),
        )]);
        let curated = Documents::from([(
            "curated-models".into(),
            json!({"schema":"curated-models/v1", "models":[flash]}),
        )]);
        let mut both = login.clone();
        both.extend(curated.clone());
        let dir = tempfile::tempdir().unwrap();
        let store = CatalogStore::open_for_store(&StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: "default".into(),
            isolation: Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: dir.path().join("store.db").to_str().unwrap().into(),
            },
        })
        .unwrap();
        let existence = |provider: &str, model: &str, value: &str, at: i64| {
            json!({"source":"models.dev", "provider_id":provider, "model_id":model,
                "fact_key":"existence", "value_json":json!(value).to_string(),
                "boundary_at_ms":at, "boundary_kind":"asserted"})
            .as_object()
            .unwrap()
            .clone()
        };
        let (start, withdrawn) = (ANNOUNCED - 2 * DAY, ANNOUNCED - DAY);
        let releases = [
            (
                1,
                start,
                login.clone(),
                vec![
                    existence("lab", "other", "present", start),
                    existence("moonshotai", "kimi-k3.2-flash", "present", start),
                ],
            ),
            (
                2,
                withdrawn,
                login,
                vec![existence(
                    "moonshotai",
                    "kimi-k3.2-flash",
                    "absent",
                    withdrawn,
                )],
            ),
            (3, ANNOUNCED + DAY, Documents::new(), Vec::new()),
            (4, ANNOUNCED + 2 * DAY, curated, Vec::new()),
            (5, ANNOUNCED + 3 * DAY, both, Vec::new()),
        ];
        let mut before = None;
        for (release, at, docs, eras) in &releases {
            let mut rows = ImportedTables::new();
            document_rows(&mut rows, before, docs, *at).unwrap();
            rows.insert("era".into(), eras.clone());
            store
                .apply_store_releases(
                    (*release == 1).then_some(&ImportedTables::new()),
                    &[ReleaseArrival {
                        published_at_ms: *at,
                        release: StoreRelease {
                            release: *release,
                            state_hash: "a".repeat(64),
                            curation_hash: "b".repeat(64),
                            applied_at_ms: *at,
                        },
                        rows,
                        upstream: None,
                    }],
                )
                .unwrap();
            before = Some(docs);
        }
        let get = |arguments: Value| {
            crate::route::serve_catalog_get(&store, arguments.to_string().as_bytes())
        };
        let at = ANNOUNCED + 1;
        for arguments in [
            json!({"provider_id":"lab", "model_id":"other", "at_ms":at}),
            json!({"paged":true, "at_ms":at}),
        ] {
            let reply = get(arguments).unwrap();
            assert!(reply.models.contains_key("lab/other"));
            assert!(reply.login_methods.is_empty());
        }
        // The newest release has both, which a current read still refuses.
        let error = get(json!({})).unwrap_err();
        assert!(error.message.contains("already curated"), "{error:?}");
    }

    #[test]
    fn a_published_cache_rule_answers_from_its_documented_start() {
        const START: i64 = 1_797_897_600_000;
        let bundled: Value =
            serde_json::from_str(include_str!("../../data/cache-lifetimes.json")).unwrap();
        let dated = bundled["rules"]
            .as_array()
            .unwrap()
            .iter()
            .find(|rule| rule["provider_id"] == "moonshotai")
            .unwrap();
        assert_eq!(dated["effective_at_ms"], START);
        let mut undated = dated.clone();
        undated.as_object_mut().unwrap().remove("effective_at_ms");
        undated["model_ids"] = json!(["undated"]);
        let docs = |rules: &[&Value]| {
            Documents::from([(
                "cache-lifetimes".into(),
                json!({"schema":"cache-lifetimes/v1", "rules":rules}),
            )])
        };
        let at = START + 5000;
        let mut rows = ImportedTables::new();
        document_rows(&mut rows, Some(&docs(&[])), &docs(&[dated, &undated]), at).unwrap();
        let starts = |model: &str| -> Vec<(i64, i64)> {
            rows["cache_lifetime_era"]
                .iter()
                .filter(|row| row["model_id"] == model)
                .map(|row| {
                    (
                        row["boundary_at_ms"].as_i64().unwrap(),
                        row["recorded_at_ms"].as_i64().unwrap(),
                    )
                })
                .collect()
        };
        assert_eq!(starts("kimi-k3.1-pro"), [(START, at), (at, at)]);
        assert_eq!(starts("undated"), [(at, at)]);
    }

    #[test]
    fn plan_prices_serve_quota_pools_in_force_at_each_instant() {
        let dir = tempfile::tempdir().unwrap();
        let store = CatalogStore::open_for_store(&StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: "default".into(),
            isolation: Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: dir.path().join("store.db").to_str().unwrap().into(),
            },
        })
        .unwrap();
        let pool = |model, at| {
            json!({"provider_id":"test-provider", "pool_id":"Fable", "models":[model],
                "source_ref":"https://example.test/quota", "quote":"Synthetic pool membership",
                "established_at_ms":at, "review_by_ms":at + 60 * 86_400_000_i64})
        };
        let old = pool("test-provider/old", 1500);
        let new = pool("test-provider/new", 2500);
        let arrival = |release, at, pool: &Value| {
            let doc = json!({"schema":"quota-pools/v1", "entries":[pool]});
            let mut rows = ImportedTables::new();
            document_rows(
                &mut rows,
                None,
                &Documents::from([("quota-pools".into(), doc)]),
                at,
            )
            .unwrap();
            ReleaseArrival {
                published_at_ms: at,
                release: StoreRelease {
                    release,
                    state_hash: "a".repeat(64),
                    curation_hash: "b".repeat(64),
                    applied_at_ms: at,
                },
                rows,
                upstream: None,
            }
        };
        store
            .apply_store_releases(
                Some(&ImportedTables::new()),
                &[arrival(1, 2000, &old), arrival(2, 3000, &new)],
            )
            .unwrap();
        let read = |arguments: Value| {
            let body =
                serde_json::to_vec(&json!({"name":"plan.prices","arguments":arguments})).unwrap();
            serde_json::to_value(crate::route::serve_tool_call(&store, &body).unwrap()).unwrap()
        };
        assert!(read(json!({"at_ms":1999})).get("quota_pools").is_none());
        for (at, expected) in [(2000, &old), (2999, &old), (3000, &new)] {
            assert_eq!(read(json!({"at_ms":at}))["quota_pools"], json!([expected]));
        }
        assert_eq!(read(json!({}))["quota_pools"], json!([new]));
    }

    #[test]
    fn plan_model_speed_tiers_follow_published_eras_without_redating_the_price() {
        let dir = tempfile::tempdir().unwrap();
        let store = CatalogStore::open(&StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: "default".into(),
            isolation: Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: dir.path().join("store.db").to_str().unwrap().into(),
            },
        })
        .unwrap();
        let original = reinstatement_document(&[(2000, 200)]);
        let mut revised = original.clone();
        revised.get_mut("plan-prices").unwrap()["cells"][0]["model_service_tiers"] = json!([{
            "mode":"ultrafast", "models":["provider/model"],
            "included_usage_rate":{"units":6,"exponent":0},
            "source_ref":"https://example.test/prices", "quote":"Synthetic model rate",
            "established_at_ms":2500, "review_by_ms":6000,
        }]);
        for (old, doc, at) in [
            (None, &original, 3000),
            (Some(&original), &revised, 4000),
            (Some(&revised), &original, 5000),
        ] {
            let mut rows = ImportedTables::new();
            document_rows(&mut rows, old, doc, at).unwrap();
            store.append_snapshot_documents(&rows).unwrap();
        }
        let read = |arguments: Value| {
            let body =
                serde_json::to_vec(&json!({"name":"plan.prices","arguments":arguments})).unwrap();
            serde_json::to_value(crate::route::serve_tool_call(&store, &body).unwrap()).unwrap()
        };
        for (at, expected) in [(3999, false), (4000, true), (4999, true), (5000, false)] {
            let reply = read(json!({"at_ms":at}));
            assert_eq!(reply["prices"][0]["boundary_at_ms"], 2000);
            assert_eq!(reply["prices"][0]["price"]["minor_units"], 200);
            assert_eq!(reply.get("service_tier_models").is_some(), expected);
            if expected {
                assert_eq!(
                    reply["service_tier_models"][0]["models"],
                    json!(["provider/model"])
                );
                assert!(reply["service_tier_models"][0].get("credit_rate").is_none());
            }
        }
        assert!(read(json!({})).get("service_tier_models").is_none());
    }

    #[test]
    fn withdrawing_model_speed_tiers_restores_legacy_current_plan_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let store = CatalogStore::open_for_store(&StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: "default".into(),
            isolation: Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: dir.path().join("store.db").to_str().unwrap().into(),
            },
        })
        .unwrap();
        let plan_wide = json!({
            "state":"established", "tiers":[{
                "tier":"fast", "included_usage_rate":{"units":25,"exponent":1}
            }],
            "source_ref":"https://example.test/prices", "established_by":"fixture",
            "established_at_ms":2000, "review_by_ms":6000,
        });
        let mut legacy = reinstatement_document(&[(2000, 200)]);
        legacy.get_mut("plan-prices").unwrap()["cells"][0]["service_tiers"] = plan_wide.clone();
        let mut scoped = legacy.clone();
        let model_groups = json!([{
            "mode":"fast", "models":["provider/model"],
            "included_usage_rate":{"units":2,"exponent":0}, "quote":"Synthetic model rate",
            "source_ref":"https://example.test/prices", "established_at_ms":2500, "review_by_ms":6000,
        }]);
        scoped.get_mut("plan-prices").unwrap()["cells"][0]["model_service_tiers"] =
            model_groups.clone();

        for (release, old, docs, at) in [
            (1, None, &legacy, 3000),
            (2, Some(&legacy), &scoped, 4000),
            (3, Some(&scoped), &legacy, 5000),
        ] {
            let mut rows = ImportedTables::new();
            document_rows(&mut rows, old, docs, at).unwrap();
            store
                .apply_store_releases(
                    (release == 1).then_some(&ImportedTables::new()),
                    &[ReleaseArrival {
                        published_at_ms: at,
                        release: StoreRelease {
                            release,
                            state_hash: "a".repeat(64),
                            curation_hash: "b".repeat(64),
                            applied_at_ms: at,
                        },
                        rows,
                        upstream: None,
                    }],
                )
                .unwrap();
        }

        let now = crate::route::now_ms();
        let stored_tiers = |at| {
            let rows = store
                .plan_prices_with_metadata_at(at, Some("provider"))
                .unwrap();
            let (_, (_, tiers, _)) = &rows[0];
            serde_json::from_str::<Value>(tiers.as_deref().unwrap()).unwrap()
        };
        assert_eq!(
            stored_tiers(4000),
            json!({"plan_wide":plan_wide,"model_service_tiers":model_groups})
        );
        assert_eq!(stored_tiers(now), plan_wide);

        let body = br#"{"name":"plan.prices","arguments":{"provider_id":"provider"}}"#;
        let reply =
            serde_json::to_value(crate::route::serve_tool_call(&store, body).unwrap()).unwrap();
        assert_eq!(reply["prices"][0]["service_tiers"], plan_wide);
        assert!(reply.get("service_tier_models").is_none());
    }

    #[test]
    fn current_reads_reuse_parsed_curation_only_for_the_same_store_and_version() {
        use fusiform_core::{BoundaryKind, ObservationOutcome, SourceId, Timestamp};
        use fusiform_store::{FactKey, NewEra, NewObservation};

        TEST_CACHE.with(|slot| slot.set(Some(Mutex::new(None))));

        let fixture = || {
            let dir = tempfile::tempdir().unwrap();
            let store = CatalogStore::open_for_store(&StorageDescriptor {
                module_id: "fusiform".into(),
                storage_namespace: "default".into(),
                isolation: Isolation::Module,
                backend: StorageBackend::Sqlite {
                    path: dir.path().join("store.db").to_str().unwrap().into(),
                },
            })
            .unwrap();
            let obs = store
                .record_observation(&NewObservation {
                    source: SourceId::ModelsDev,
                    observed_at: Timestamp(1000),
                    outcome: ObservationOutcome::Seeded,
                    normalized_hash: None,
                    raw_hash: None,
                    etag: None,
                    duration_ms: None,
                    detail: None,
                })
                .unwrap();
            store
                .append_eras(&[NewEra {
                    source: SourceId::ModelsDev,
                    provider_id: "fixture".into(),
                    model_id: "model".into(),
                    fact_key: FactKey::existence(),
                    value_json: r#""present""#.into(),
                    boundary_at: Timestamp(1000),
                    boundary_kind: BoundaryKind::Seed,
                    observation_id: None,
                }])
                .unwrap();
            (store, dir, obs)
        };
        let (store, _dir, obs) = fixture();
        let (other, _other_dir, _) = fixture();
        let read = |store, args| crate::route::serve_catalog_get(store, args).unwrap();
        let current = br#"{"provider_id":"fixture","model_id":"model"}"#.as_slice();
        let dated = br#"{"provider_id":"fixture","model_id":"model","at_ms":1000}"#.as_slice();
        let measure = |operation: &dyn Fn()| {
            PUBLISHED_LOAD_COUNT.with(|count| count.set(0));
            operation();
            PUBLISHED_LOAD_COUNT.with(|count| count.get())
        };
        assert_eq!(
            measure(&|| {
                assert_eq!(read(&store, current).models, read(&store, current).models);
            }),
            1,
            "current reads parsed the same catalog version more than once"
        );
        assert_eq!(
            measure(&|| {
                read(&other, current);
            }),
            1
        );
        store.advance_catalog_version(obs, Timestamp(2000)).unwrap();
        assert_eq!(
            measure(&|| {
                read(&store, current);
            }),
            1
        );
        assert_eq!(
            measure(&|| {
                read(&store, dated);
                read(&store, dated);
            }),
            2
        );
    }

    #[test]
    fn history_does_not_load_unrelated_published_curation_at_cutpoints() {
        use fusiform_core::{BoundaryKind, ObservationOutcome, SourceId, Timestamp};
        use fusiform_store::{FactKey, NewCuratedModel, NewEra, NewObservation};
        use std::time::Instant;

        let dir = tempfile::tempdir().unwrap();
        let store = CatalogStore::open_for_store(&StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: "default".into(),
            isolation: Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: dir.path().join("store.db").to_str().unwrap().into(),
            },
        })
        .unwrap();
        let source = SourceId::ModelsDev;
        store
            .record_observation(&NewObservation {
                source,
                observed_at: Timestamp(1_000),
                outcome: ObservationOutcome::Seeded,
                normalized_hash: None,
                raw_hash: None,
                etag: None,
                duration_ms: None,
                detail: None,
            })
            .unwrap();
        let era = |key: &str, value: String, at| NewEra {
            source,
            provider_id: "fixture".into(),
            model_id: "model".into(),
            fact_key: FactKey::from_stored(key.into()),
            value_json: value,
            boundary_at: Timestamp(at),
            boundary_kind: BoundaryKind::Asserted,
            observation_id: None,
        };
        let mut eras = vec![
            era("existence", r#""present""#.into(), 1_000),
            era("limit.context", "100".into(), 1_000),
        ];
        eras.extend((0..96).map(|i| era("limit.context", i.to_string(), 1_100 + i)));
        store.append_eras(&eras).unwrap();
        let request = br#"{"provider_id":"fixture","model_id":"model","fact_key":"limit.context","served":true}"#;
        let read = || {
            crate::route::serve_history(&store, request)
                .unwrap()
                .served
                .unwrap()
        };
        let expected = read();
        assert_eq!(expected.len(), 97);
        let timed = || {
            let start = Instant::now();
            let actual = read();
            let elapsed = start.elapsed();
            assert_eq!(actual, expected);
            elapsed
        };
        let baseline = [timed(), timed(), timed()];
        let cards: Vec<_> = (0..1_000)
            .map(|i| NewCuratedModel {
                provider_id: "unrelated".into(),
                model_id: format!("model-{i}"),
                facts: [("model.name".into(), json!(format!("Unrelated {i}")))].into(),
                auth_methods: Vec::new(),
                source_ref: "https://example.test/card".into(),
                established_by: None,
                established_at_ms: 1_000,
                review_by_ms: 10_000,
            })
            .collect();
        assert_eq!(
            store.append_curated_models(&cards, &[], 1_000).unwrap(),
            1_000
        );
        timed();
        PUBLISHED_LOAD_COUNT.with(|count| count.set(0));
        let background = [timed(), timed(), timed()];
        eprintln!("97 boundaries, identical timelines: no unrelated cards {baseline:?}; 1,000 unrelated cards {background:?}");
        assert_eq!(
            PUBLISHED_LOAD_COUNT.with(|count| count.get()),
            0,
            "exact upstream history should not load the whole published curation"
        );
    }

    #[test]
    fn cold_page_only_loads_published_curation_once() {
        use fusiform_core::{BoundaryKind, SourceId, Timestamp};
        use fusiform_store::{FactKey, NewEra};
        use std::time::Instant;

        let data = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("data");
        let docs: Documents = VendorDocument::ALL
            .iter()
            .map(|&(_, name)| {
                let bytes = std::fs::read(data.join(format!("{name}.json"))).unwrap();
                (name.to_owned(), serde_json::from_slice(&bytes).unwrap())
            })
            .collect();
        let dir = tempfile::tempdir().unwrap();
        let store = CatalogStore::open_for_store(&StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: "default".into(),
            isolation: Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: dir.path().join("store.db").to_str().unwrap().into(),
            },
        })
        .unwrap();
        let at = 1_795_017_199_166;
        let mut rows = ImportedTables::new();
        document_rows(&mut rows, Some(&Documents::new()), &docs, at).unwrap();
        store
            .apply_store_releases(
                Some(&ImportedTables::new()),
                &[ReleaseArrival {
                    published_at_ms: at,
                    release: StoreRelease {
                        release: 1,
                        state_hash: "a".repeat(64),
                        curation_hash: "b".repeat(64),
                        applied_at_ms: at,
                    },
                    rows,
                    upstream: None,
                }],
            )
            .unwrap();
        let eras: Vec<_> = (0..64)
            .map(|i| NewEra {
                source: SourceId::ModelsDev,
                provider_id: format!("synthetic-{i:02}"),
                model_id: "model".into(),
                fact_key: FactKey::existence(),
                value_json: json!("present").to_string(),
                boundary_at: Timestamp(at),
                boundary_kind: BoundaryKind::Seed,
                observation_id: None,
            })
            .collect();
        store.append_eras(&eras).unwrap();

        let timed = |args: &[u8]| {
            PUBLISHED_LOAD_COUNT.with(|count| count.set(0));
            let start = Instant::now();
            let result = crate::route::serve_catalog_get(&store, args).unwrap();
            let loads = PUBLISHED_LOAD_COUNT.with(|count| count.get());
            (result, start.elapsed(), loads)
        };
        TEST_CACHE.with(|slot| slot.set(Some(Mutex::new(None))));
        let (plain, unpaged, _) = timed(br#"{"fact_prefixes":["existence"]}"#);
        store
            .advance_catalog_version_at_start(Timestamp(at + 1))
            .unwrap();
        let args = br#"{"paged":true,"fact_prefixes":["existence"]}"#;
        let (first, cold, cold_loads) = timed(args);
        let (second, warm, warm_loads) = timed(args);
        eprintln!("64 upstream providers, {} served models: unpaged={unpaged:?}, cold={cold:?}, warm={warm:?}, cold loads={cold_loads}", first.models.len());
        assert_eq!(first.models, plain.models);
        assert_eq!(first.models, second.models);
        assert!(first.next_page_token.is_none());
        assert_eq!(cold_loads, 1);
        assert_eq!(warm_loads, 0);
    }

    #[test]
    fn published_provider_vector_is_accepted_but_unknown_document_refused() {
        let document =
            serde_json::from_str(include_str!("../../data/curated-providers.json")).unwrap();
        let documents = BTreeMap::from([("curated-providers".into(), document)]);
        validate_published(&documents, &Upstream::new()).unwrap();

        let unknown = BTreeMap::from([("unknown-document".into(), json!({}))]);
        assert!(validate_published(&unknown, &Upstream::new())
            .unwrap_err()
            .contains("unrecognized published vendor document"));
    }

    fn skipped_identity_is_visible_as_retired(name: &str, doc: Value) {
        let docs = Documents::from([(name.into(), doc)]);
        assert!(validate_published(&docs, &Upstream::new()).is_err());
        let at = 2000;
        let raw = json!({"version":1,"approved_at_ms":null,"approved_drafts":[],
            "grades":{},"effort_grades":{},"kind_grades":{},"workload_efforts":{},
            "decommissioned":{},"vendor_facts":docs});
        let curation = fusiform_release::project_received_curation(&raw, |_| true).unwrap();
        assert_eq!(curation.skips.report(1).unwrap().count, 1);
        let mut rows = ImportedTables::new();
        received_document_rows(&mut rows, None, &curation, at).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store = CatalogStore::open_for_store(&StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: name.into(),
            isolation: Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: dir.path().join("store.db").to_str().unwrap().into(),
            },
        })
        .unwrap();
        store
            .apply_store_releases(
                Some(&ImportedTables::new()),
                &[ReleaseArrival {
                    published_at_ms: at,
                    release: StoreRelease {
                        release: 1,
                        state_hash: "a".repeat(64),
                        curation_hash: "b".repeat(64),
                        applied_at_ms: at,
                    },
                    rows,
                    upstream: None,
                }],
            )
            .unwrap();
        let read = |params: &[u8]| crate::route::serve_catalog_get(&store, params).unwrap();
        assert!(!read(br#"{}"#).models.contains_key("p/future"));
        let visible = read(br#"{"include_retired":true}"#);
        assert_eq!(
            visible.models["p/future"],
            BTreeMap::from([("existence".into(), json!("absent"))])
        );
        let named = read(br#"{"provider_id":"p","model_id":"future"}"#);
        assert_eq!(named.retired[0].retired_at_ms, at);
        let paged = read(br#"{"include_retired":true,"paged":true}"#);
        assert_eq!(paged.models["p/future"], visible.models["p/future"]);
    }

    #[test]
    fn a_skipped_alias_row_is_served_as_retired() {
        skipped_identity_is_visible_as_retired(
            "model-aliases",
            json!({"aliases":[{
                "provider_id":"p","model_id":"future","target":{"provider_id":"p","model_id":"target"},
                "basis":"Fixture alias","source_ref":"https://example.test/fixture", "established_at_ms":1,
                "review_by_ms":1 + 60 * 86_400_000_i64,"limit_output":{"value":1024}
            }]}),
        );
    }

    #[test]
    fn a_skipped_curated_model_row_is_served_as_retired() {
        skipped_identity_is_visible_as_retired(
            "curated-models",
            json!({"models":[{
                "provider_id":"p","model_id":"future","auth_methods":["apikey"],
                "source_ref":"https://example.test/fixture","established_at_ms":1,
                "review_by_ms":1 + 60 * 86_400_000_i64,"facts":{"model.name":"Fixture"},"future_scope":"beta"
            }]}),
        );
    }

    #[test]
    fn stored_wire_curation_ignores_retired_completeness_when_serving() {
        use fusiform_core::{BoundaryKind, SourceId, Timestamp};
        use fusiform_store::{FactKey, NewEra};

        let dir = tempfile::tempdir().unwrap();
        let store = CatalogStore::open_for_store(&StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: "default".into(),
            isolation: Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: dir.path().join("store.db").to_string_lossy().into_owned(),
            },
        })
        .unwrap();
        let docs = Documents::from([(
            "wire-corrections".into(),
            serde_json::from_str(include_str!(
                "../../../fusiform-release/fixtures/legacy-wire-corrections.json"
            ))
            .unwrap(),
        )]);
        validate_received(&docs).unwrap();
        let mut rows = ImportedTables::new();
        let at = 1795629037000;
        document_rows(&mut rows, None, &docs, at).unwrap();
        store
            .apply_store_releases(
                Some(&ImportedTables::new()),
                &[ReleaseArrival {
                    published_at_ms: at,
                    release: StoreRelease {
                        release: 1,
                        state_hash: "a".repeat(64),
                        curation_hash: "b".repeat(64),
                        applied_at_ms: at,
                    },
                    rows,
                    upstream: None,
                }],
            )
            .unwrap();
        let observed = json!({
            "value": "https://opencode.ai/inference/go/openai/v1",
            "from": "model"
        });
        let eras = ["beam-free", "hy4-flash-free"]
            .into_iter()
            .flat_map(|model| {
                [
                    ("existence", json!("present")),
                    ("wire.api", observed.clone()),
                ]
                .map(|(key, value)| NewEra {
                    source: SourceId::ModelsDev,
                    provider_id: "opencode-go".into(),
                    model_id: model.into(),
                    fact_key: FactKey::from_stored(key.into()),
                    value_json: value.to_string(),
                    boundary_at: Timestamp(at),
                    boundary_kind: BoundaryKind::Seed,
                    observation_id: None,
                })
            });
        store.append_eras(&eras.collect::<Vec<_>>()).unwrap();
        let result =
            crate::route::serve_catalog_get(&store, br#"{"provider_id":"opencode-go"}"#).unwrap();
        assert_eq!(
            result.models["opencode-go/hy4-flash-free"].get("wire.api"),
            Some(&observed)
        );
        assert_eq!(
            result.models["opencode-go/beam-free"]["wire.api"]["from"],
            "curated"
        );
        assert_eq!(result.wire_corrections.len(), 1);
        assert_eq!(result.wire_corrections[0].model, "beam-free");
    }

    #[test]
    fn a_consumer_keeps_a_login_allowlist_whose_row_upstream_withdrew() {
        let row = |model: &str| {
            json!({
                "provider_id": "openai", "model_id": model, "auth_methods": ["apikey"],
                "source_ref": "https://example.test/codex", "quote": "Synthetic listing",
                "established_at_ms": 1, "review_by_ms": 1 + 60 * 86_400_000_i64,
            })
        };
        let documents = BTreeMap::from([(
            "login-methods".into(),
            json!({"models": [row("served"), row("withdrawn")]}),
        )]);
        let mut upstream = Upstream::new();
        upstream.insert(
            "openai".into(),
            fusiform_release::ProviderFacts {
                provider: BTreeMap::new(),
                models: BTreeMap::from([("served".into(), BTreeMap::new())]),
            },
        );
        // A release that only changes something else still carries this
        // allowlist, so refusing it would stop the consumer for good.
        validate_received(&documents).unwrap();
        // The writer still has to remove the withdrawn row before it publishes.
        assert!(validate_published(&documents, &upstream)
            .unwrap_err()
            .contains("openai/withdrawn: row is neither an upstream model nor a current alias"));
        let typo = BTreeMap::from([(
            "login-methods".into(),
            json!({"models": [row("served"), {"provider_id": "openai"}]}),
        )]);
        let received = validate_received(&typo).unwrap();
        assert_eq!(
            received.documents["login-methods"]["models"],
            json!([row("served")])
        );
        assert_eq!(received.skips.report(96).unwrap().count, 1);
    }

    #[test]
    fn every_published_document_is_applied_and_loaded_for_its_role() {
        use VendorDocument::*;

        let data = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("data");
        let mut documents: Documents = VendorDocument::ALL
            .iter()
            .map(|&(_, name)| {
                let bytes = std::fs::read(data.join(format!("{name}.json"))).unwrap();
                (name.to_owned(), serde_json::from_slice(&bytes).unwrap())
            })
            .collect();
        // The committed canonical-link document is allowed to be empty. A
        // synthetic claim makes a missing load visible even in that case.
        let links = documents.get_mut("canonical-links").unwrap();
        links["links"].as_array_mut().unwrap().push(json!({
            "provider_id": "test-proxy", "model_id": "sample", "canonical_id": "test-lab/sample",
            "source_ref": "https://example.test/proxy", "quote": "Synthetic proxy listing",
            "lab_source_ref": "https://example.test/lab", "lab_quote": "Synthetic lab listing",
            "established_by": "fusiform", "established_at_ms": 1,
            "review_by_ms": 1 + 60 * 86_400_000_i64,
        }));
        let mut upstream = Upstream::new();
        let aliases =
            curate::aliases::load_reporting_rejects(&documents["model-aliases"].to_string()).0;
        // The stand-in catalog must include the model identities named by
        // shipped documents so their draft membership checks can run.
        let login_ids = documents["login-methods"]["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                (
                    row["provider_id"].as_str().unwrap().to_owned(),
                    row["model_id"].as_str().unwrap().to_owned(),
                )
            });
        let pool_ids = documents["quota-pools"]["entries"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|entry| entry["models"].as_array().unwrap())
            .map(|model| {
                let (provider, model) = model.as_str().unwrap().split_once('/').unwrap();
                (provider.to_owned(), model.to_owned())
            })
            .collect::<Vec<_>>();
        let attachment_ids = documents["attachment-limits"]["providers"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|row| {
                let provider = row["provider_id"].as_str().unwrap();
                row["limits"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .flat_map(|limit| {
                        limit
                            .get("models")
                            .map(|ids| ids.as_array().unwrap())
                            .into_iter()
                            .flatten()
                    })
                    .map(move |id| (provider.to_owned(), id.as_str().unwrap().to_owned()))
            });
        let window_ids = documents["time-windows"]["entries"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|entry| {
                let provider = entry["provider"].as_str().unwrap();
                entry
                    .get("models")
                    .map(|ids| ids.as_array().unwrap())
                    .into_iter()
                    .flatten()
                    .map(move |id| (provider.to_owned(), id.as_str().unwrap().to_owned()))
            });
        for id in login_ids
            .chain(pool_ids)
            .chain(attachment_ids)
            .chain(window_ids)
        {
            if aliases.contains_key(&id) {
                continue;
            }
            upstream
                .entry(id.0)
                .or_insert_with(|| fusiform_release::ProviderFacts {
                    provider: BTreeMap::new(),
                    models: BTreeMap::new(),
                })
                .models
                .insert(id.1, BTreeMap::new());
        }
        let (provider, model) = aliases.keys().next().expect("at least one current alias");
        let pools = documents.get_mut("quota-pools").unwrap();
        pools["entries"].as_array_mut().unwrap().push(json!({
            "provider_id":provider, "pool_id":"synthetic", "models":[format!("{provider}/{model}")],
            "source_ref":"https://example.test/quota", "quote":"Synthetic pool membership",
            "established_at_ms":1000, "review_by_ms":5_184_001_000_i64,
        }));
        documents.insert("charge-basis".into(), json!({
            "schema":"charge-basis/v1", "entries":[{
                "provider_id":provider, "auth_method":"apikey", "basis":"metered_api",
                "established_at_ms":1000, "review_by_ms":5_184_001_000_i64,
                "source":{"ref":"https://example.test/pricing", "quote":"Synthetic API billing."},
            }],
        }));
        upstream
            .entry(provider.clone())
            .or_insert_with(|| fusiform_release::ProviderFacts {
                provider: BTreeMap::new(),
                models: BTreeMap::new(),
            });
        validate_published(&documents, &upstream).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let store = CatalogStore::open_for_store(&StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: "default".into(),
            isolation: Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: dir.path().join("store.db").to_str().unwrap().into(),
            },
        })
        .unwrap();
        let at = 1_795_017_199_166;
        let mut rows = ImportedTables::new();
        // Model a curation change after bootstrap. On the first release the
        // dedicated tables (plan prices, curated rows, overrides) are already
        // filled from the store's history base file, whose hash the snapshot
        // attests, so this test passes no previous documents and only checks
        // what a later curation change writes.
        document_rows(&mut rows, Some(&Documents::new()), &documents, at).unwrap();
        store
            .apply_store_releases(
                Some(&ImportedTables::new()),
                &[ReleaseArrival {
                    published_at_ms: at,
                    release: StoreRelease {
                        release: 1,
                        state_hash: "a".repeat(64),
                        curation_hash: "b".repeat(64),
                        applied_at_ms: at,
                    },
                    rows,
                    upstream: None,
                }],
            )
            .unwrap();
        let persisted = store.store_documents_at(Some(at)).unwrap();
        let served = PublishedCuration::load(&store, Some(at)).unwrap();
        for &(kind, name) in VendorDocument::ALL {
            if dedicated_table(kind).is_some() {
                assert!(
                    !persisted.contains_key(name),
                    "{name} belongs in its dedicated era"
                );
            } else {
                let raw: Value = serde_json::from_str(&persisted[name]).unwrap();
                assert_eq!(raw, documents[name], "{name} must round-trip intact");
            }
            let loaded = match kind {
                AttachmentLimits => !served.attachment_limits.is_empty(),
                BillingPlanes => !served.billing_planes.is_empty(),
                CacheLifetimes => !served.cache_lifetimes.is_empty(),
                CanonicalLinks => served
                    .canonical_links
                    .get(&("test-proxy".into(), "sample".into()))
                    .is_some_and(|link| link.canonical_id == "test-lab/sample"),
                CuratedModels => !served.curated_models.models.is_empty(),
                FactOverrides => !served.fact_overrides.is_empty(),
                InputAudioPerToken => !served.input_audio.is_empty(),
                LoginMethods => {
                    let current = PublishedCuration::load(&store, None).unwrap();
                    served.login_methods.is_empty() && !current.login_methods.is_empty()
                }
                ModelAliases => !served.aliases.is_empty(),
                ModelCreators => !served.creators.is_empty(),
                ModelLineage => {
                    let (model, lineage) = documents[name]["models"]["entries"]
                        .as_object()
                        .unwrap()
                        .iter()
                        .next()
                        .unwrap();
                    served.model_lineage.lookup(model, None, None, false) == lineage.as_str()
                }
                ChargeBasis | CreditBilling | PlanPrices | QuotaPools => {
                    // These documents are served by plan.prices, not catalog.get.
                    let body =
                        serde_json::to_vec(&json!({"name":"plan.prices","arguments":{"at_ms":at}}))
                            .unwrap();
                    let response = crate::route::serve_tool_call(&store, &body).unwrap();
                    let response = serde_json::to_value(response).unwrap();
                    match kind {
                        PlanPrices => !response["prices"].as_array().unwrap().is_empty(),
                        QuotaPools => response["quota_pools"] == documents[name]["entries"],
                        ChargeBasis => response["charge_basis"] == documents[name]["entries"],
                        CreditBilling => response["credit_billing"] == documents[name]["entries"],
                        _ => unreachable!(),
                    }
                }
                SpeedTwins => !served.speed_twins.is_empty(),
                TemperatureRanges => !served.temperature_ranges.is_empty(),
                // Cut at each read's instant by catalog.get and catalog.history.
                TimeWindows => {
                    served.time_windows.len()
                        == documents[name]["entries"].as_array().unwrap().len()
                }
                WireCorrections => !served.wire_corrections.is_empty(),
                WireFamilies => !served.wire_families.is_empty(),
                // Test-vector and upstream-ingest inputs, respectively. The
                // consumer retains the signed documents without serving them.
                CuratedProviders | OutputAudioPerToken => continue,
            };
            assert!(loaded, "{name} did not reach its serving input");
        }
    }

    #[test]
    fn charge_basis_only_release_advances_rates_version_and_adds_vendor_dated_history() {
        let dir = tempfile::tempdir().unwrap();
        let store = CatalogStore::open_for_store(&StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: "default".into(),
            isolation: Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: dir.path().join("store.db").to_str().unwrap().into(),
            },
        })
        .unwrap();
        let row = |date, basis| {
            json!({
                "provider_id":"p", "auth_method":"oauth", "basis":basis,
                "established_at_ms":date,
                "source":{"ref":"https://example.test/billing", "quote":"Synthetic billing."},
            })
        };
        let older = row(1000, "metered_api");
        let newer = row(2000, "subscription_included");
        let docs = |entries| {
            Documents::from([(
                "charge-basis".into(),
                json!({
                    "schema":"charge-basis/v1", "entries":entries,
                }),
            )])
        };
        let first = docs(vec![older.clone()]);
        let changed = docs(vec![newer.clone(), older.clone()]);
        let apply = |release, previous, current, curation_hash| {
            let at = 3000 + release as i64;
            let base = ImportedTables::new();
            let mut rows = ImportedTables::new();
            document_rows(&mut rows, previous, current, at).unwrap();
            assert!(rows.keys().all(|table| table == "store_document_era"));
            store
                .apply_store_releases(
                    (release == 1).then_some(&base),
                    &[ReleaseArrival {
                        published_at_ms: at,
                        release: StoreRelease {
                            release,
                            state_hash: format!("{release:064x}"),
                            curation_hash,
                            applied_at_ms: at,
                        },
                        rows,
                        upstream: None,
                    }],
                )
                .unwrap();
        };
        let read = |at_ms| {
            let request = json!({"name":"plan.prices", "arguments":{"at_ms":at_ms}});
            let response =
                crate::route::serve_tool_call(&store, &serde_json::to_vec(&request).unwrap())
                    .unwrap();
            serde_json::to_value(response).unwrap()["charge_basis"].clone()
        };
        apply(1, None, &first, "a".repeat(64));
        assert_eq!(store.rates_version(), 3001);
        assert_eq!(read(2000), json!([older]));

        apply(2, Some(&first), &changed, "b".repeat(64));
        assert_eq!(store.rates_version(), 3002);
        assert_eq!(read(999), json!([]));
        assert_eq!(read(1999), json!([older]));
        let mut superseded = older;
        superseded["until_ms"] = json!(2000);
        assert_eq!(read(2000), json!([superseded, newer]));

        apply(3, Some(&changed), &changed, "b".repeat(64));
        assert_eq!(store.catalog_version().unwrap(), 3003);
        assert_eq!(store.rates_version(), 3002);

        let mut plan_changed = changed.clone();
        plan_changed.get_mut("charge-basis").unwrap()["plans"] = json!([{
            "provider_id":"openai", "tier":"plus", "basis":"subscription_included",
            "established_at_ms":2000,
            "source":{"ref":"https://example.test/billing", "quote":"Synthetic billing."},
        }]);
        apply(4, Some(&changed), &plan_changed, "c".repeat(64));
        assert_eq!(store.rates_version(), 3004);
    }

    #[test]
    fn plan_price_reply_does_not_mix_releases() {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(
            CatalogStore::open_for_store(&StorageDescriptor {
                module_id: "fusiform".into(),
                storage_namespace: "default".into(),
                isolation: Isolation::Module,
                backend: StorageBackend::Sqlite {
                    path: dir.path().join("store.db").to_string_lossy().into_owned(),
                },
            })
            .unwrap(),
        );
        let arrival = |release, price, limit, quote, published_at_ms| {
            let concurrency = json!({"limit":limit,"quote":quote,"scope":"account",
                "established_at_ms":1500,"review_by_ms":6000,"source_ref":"https://example.test/prices"});
            let row = json!({"provider_id":"provider","tier":"pro", "boundary_at_ms":1000,
                "boundary_kind":"asserted","established_by":"operator", "source_ref":"https://example.test/prices",
                "established_at_ms":1500, "review_by_ms":6000,
                "currency":"USD","exponent":2,"period":"month","minor_units":price,
                "concurrency_json":concurrency.to_string()});
            let pools = json!({"schema":"quota-pools/v1", "entries":[{
                "provider_id":"provider", "pool_id":"weekly", "models":[format!("provider/model-{release}")],
                "source_ref":"https://example.test/quota", "quote":"Synthetic pool membership",
                "established_at_ms":1500, "review_by_ms":1500 + 60 * 86_400_000_i64,
            }]});
            let pools = json!({"document":"quota-pools", "document_json":pools.to_string(),
                "recorded_at_ms":published_at_ms});
            ReleaseArrival {
                published_at_ms,
                release: StoreRelease {
                    release,
                    state_hash: "a".repeat(64),
                    curation_hash: "b".repeat(64),
                    applied_at_ms: published_at_ms,
                },
                rows: ImportedTables::from([
                    (
                        "plan_price_era".into(),
                        vec![row.as_object().unwrap().clone()],
                    ),
                    (
                        "store_document_era".into(),
                        vec![pools.as_object().unwrap().clone()],
                    ),
                ]),
                upstream: None,
            }
        };
        store
            .apply_store_releases(
                Some(&ImportedTables::new()),
                &[arrival(
                    1,
                    1000,
                    2,
                    "Two concurrent requests per account",
                    2000,
                )],
            )
            .unwrap();
        let writer = std::sync::Arc::clone(&store);
        crate::route::AFTER_PLAN_PRICE_READ.with(|slot| {
            slot.replace(Some(Box::new(move || {
                writer
                    .apply_store_releases(
                        None,
                        &[arrival(
                            2,
                            2000,
                            4,
                            "Four concurrent requests per account",
                            2500,
                        )],
                    )
                    .unwrap();
            })))
        });
        let read =
            || {
                let reply = crate::route::serve_tool_call(&store,
                br#"{"name":"plan.prices","arguments":{"provider_id":"provider","at_ms":3000}}"#,
            ).unwrap();
                serde_json::to_value(reply).unwrap()
            };
        let with_interleaved_commit = read();
        assert_eq!(store.latest_store_release().unwrap().unwrap().release, 2);
        assert_eq!(
            with_interleaved_commit["prices"][0]["price"]["minor_units"],
            1000
        );
        assert_eq!(
            with_interleaved_commit["prices"][0]["concurrency"]["limit"],
            2
        );
        assert_eq!(
            with_interleaved_commit["quota_pools"][0]["models"],
            json!(["provider/model-1"])
        );
        let after_commit = read();
        assert_eq!(after_commit["prices"][0]["price"]["minor_units"], 2000);
        assert_eq!(after_commit["prices"][0]["concurrency"]["limit"], 4);
        assert_eq!(
            after_commit["quota_pools"][0]["models"],
            json!(["provider/model-2"])
        );
    }

    #[test]
    fn plan_names_follow_dated_price_eras() {
        let dir = tempfile::tempdir().unwrap();
        let store = CatalogStore::open_for_store(&StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: "default".into(),
            isolation: Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: dir.path().join("store.db").to_string_lossy().into_owned(),
            },
        })
        .unwrap();
        let base = ImportedTables::new();
        let mut previous = None;
        for (index, name) in [None, Some("Original label"), Some("Renamed"), None]
            .into_iter()
            .enumerate()
        {
            let release = index as u64 + 1;
            let at = 3000 + release as i64;
            let mut cell = json!({"provider_id":"provider","tier":"pro", "boundary_at_ms":1000,
                "established_by":"operator", "source_ref":"https://example.test/prices",
                "established_at_ms":1000, "review_by_ms":6000,
                "price":{"currency":"USD","exponent":2,"period":"month","minor_units":200}});
            if let Some(name) = name {
                cell["name"] = json!(name);
            }
            let docs = if release < 4 {
                Documents::from([("plan-prices".into(), json!({"cells":[cell]}))])
            } else {
                Documents::new()
            };
            let mut rows = ImportedTables::new();
            document_rows(&mut rows, previous.as_ref(), &docs, at).unwrap();
            assert_eq!(rows["plan_price_era"].len(), 1);
            store
                .apply_store_releases(
                    (release == 1).then_some(&base),
                    &[ReleaseArrival {
                        published_at_ms: at,
                        release: StoreRelease {
                            release,
                            state_hash: format!("{release:064x}"),
                            curation_hash: format!("{release:064x}"),
                            applied_at_ms: at,
                        },
                        rows,
                        upstream: None,
                    }],
                )
                .unwrap();
            assert_eq!(store.catalog_version().unwrap(), at);
            assert_eq!(store.rates_version(), 3000 + release);
            previous = Some(docs);
        }

        for (at, expected) in [
            (3001, None),
            (3002, Some("Original label")),
            (3003, Some("Renamed")),
        ] {
            let rows = store.plan_prices_at(at, Some("provider")).unwrap();
            assert_eq!(rows[0].name.as_deref(), expected);
            assert_eq!(rows[0].minor_units, Some(200));
            assert_eq!(rows[0].boundary_at_ms, 1000, "a rename is not a reprice");
        }
        let withdrawn = store.plan_prices_at(3004, Some("provider")).unwrap();
        assert_eq!(
            withdrawn[0].refusal_reason.as_deref(),
            Some(fusiform_store::UNCURATED)
        );
        assert_eq!(withdrawn[0].name, None);
    }

    #[test]
    fn plan_backfills_and_document_withdrawals_keep_effective_history() {
        let dir = tempfile::tempdir().unwrap();
        let store = CatalogStore::open_for_store(&StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: "default".into(),
            isolation: Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: dir.path().join("store.db").to_string_lossy().into_owned(),
            },
        })
        .unwrap();
        let cell = |boundary, amount| {
            json!({"provider_id":"provider","tier":"pro","name":"Pro", "boundary_at_ms":boundary,
                "established_by":"operator", "source_ref":"https://example.test/prices",
                "established_at_ms":3000, "review_by_ms":6000,
                "price":{"currency":"USD","exponent":2,"period":"month","minor_units":amount}})
        };
        let documents = |cells| BTreeMap::from([("plan-prices".into(), json!({"cells":cells}))]);
        let later = cell(2000, 200);
        let earlier = cell(1000, 100);
        let first = documents(vec![later.clone()]);
        let both = documents(vec![later, earlier.clone()]);
        let remaining = documents(vec![earlier]);
        let withdrawn = Documents::new();
        let apply = |release, old, docs, at| {
            let mut rows = ImportedTables::new();
            validate_published(docs, &Upstream::default()).unwrap();
            validate_received(docs).unwrap();
            document_rows(&mut rows, old, docs, at).unwrap();
            let base = ImportedTables::new();
            store
                .apply_store_releases(
                    (release == 1).then_some(&base),
                    &[ReleaseArrival {
                        published_at_ms: at,
                        release: StoreRelease {
                            release,
                            state_hash: "a".repeat(64),
                            curation_hash: "b".repeat(64),
                            applied_at_ms: at,
                        },
                        rows,
                        upstream: None,
                    }],
                )
                .unwrap();
        };
        let read = |at| store.plan_prices_at(at, Some("provider")).unwrap();
        let price = |at| read(at).first().and_then(|row| row.minor_units);

        apply(1, None, &first, 3001);
        apply(2, Some(&first), &both, 3002);
        assert_eq!(store.latest_store_release().unwrap().unwrap().release, 2);
        assert_eq!(price(1500), Some(100), "the cursor skipped the backfill");
        assert_eq!(
            price(2500),
            Some(200),
            "the backfill won over a later price"
        );

        apply(3, Some(&both), &first, 3003);
        assert_eq!(price(1500), Some(100));
        assert_eq!(price(3003), Some(200), "removed only an older boundary");

        apply(4, Some(&first), &both, 3004);
        apply(5, Some(&both), &remaining, 3005);
        assert_eq!(price(2500), Some(200));
        assert_eq!(price(3004), Some(200));
        assert_eq!(price(3005), Some(100), "reasserted the remaining claim");

        apply(6, Some(&remaining), &withdrawn, 3006);
        assert_eq!(price(3005), Some(100));
        assert_eq!(
            read(3006)[0].refusal_reason.as_deref(),
            Some(fusiform_store::UNCURATED)
        );
    }

    fn prices_after_plan_reinstatement(
        original: &Documents,
        interim: &Documents,
    ) -> Vec<Option<i64>> {
        let dir = tempfile::tempdir().unwrap();
        let store = CatalogStore::open_for_store(&StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: "default".into(),
            isolation: Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: dir.path().join("store.db").to_string_lossy().into_owned(),
            },
        })
        .unwrap();
        let base = ImportedTables::new();
        for (release, old, docs, at) in [
            (1, None, original, 3001),
            (2, Some(original), interim, 3002),
            (3, Some(interim), original, 3003),
        ] {
            let mut rows = ImportedTables::new();
            validate_published(docs, &Upstream::default()).unwrap();
            validate_received(docs).unwrap();
            document_rows(&mut rows, old, docs, at).unwrap();
            store
                .apply_store_releases(
                    (release == 1).then_some(&base),
                    &[ReleaseArrival {
                        published_at_ms: at,
                        release: StoreRelease {
                            release,
                            state_hash: "a".repeat(64),
                            curation_hash: "b".repeat(64),
                            applied_at_ms: at,
                        },
                        rows,
                        upstream: None,
                    }],
                )
                .unwrap();
        }
        (3001..=3003)
            .map(|at| store.plan_prices_at(at, Some("provider")).unwrap()[0].minor_units)
            .collect()
    }

    fn reinstatement_document(prices: &[(i64, i64)]) -> Documents {
        let cells: Vec<_> = prices
            .iter()
            .map(|(boundary, amount)| {
                json!({"provider_id":"provider","tier":"pro","name":"Pro", "boundary_at_ms":boundary,
                "established_by":"operator", "source_ref":"https://example.test/prices",
                "established_at_ms":3000, "review_by_ms":6000,
                "price":{"currency":"USD","exponent":2,"period":"month","minor_units":amount}})
            })
            .collect();
        BTreeMap::from([("plan-prices".to_string(), json!({ "cells": cells }))])
    }

    #[test]
    fn a_republished_plan_tier_is_served_again() {
        let listed = reinstatement_document(&[(2000, 200)]);
        assert_eq!(
            prices_after_plan_reinstatement(&listed, &Documents::new()),
            [Some(200), None, Some(200)],
            "the republished tier must win over the tombstone without hiding the withdrawal"
        );
    }

    #[test]
    fn a_reinstated_later_plan_claim_is_served() {
        let both = reinstatement_document(&[(2000, 200), (1000, 100)]);
        let earlier_only = reinstatement_document(&[(1000, 100)]);
        assert_eq!(
            prices_after_plan_reinstatement(&both, &earlier_only),
            [Some(200), Some(100), Some(200)],
            "the reinstated price must win over the temporary replacement"
        );
    }

    #[test]
    fn a_plan_refusal_is_authored_and_served_without_entitlements() {
        let cap = json!({"limit":3,"scope":"account","quote":"Synthetic cap",
            "source_ref":"https://example.test/caps","established_at_ms":1,"review_by_ms":2});
        let fast = json!({"state":"established","source_ref":"https://example.test/speed",
            "tiers":[{"tier":"fast","included_usage_rate":{"units":2,"exponent":0}}],
            "established_by":"operator","established_at_ms":1,"review_by_ms":2});
        let mut priced = reinstatement_document(&[(2000, 200)]);
        let cell = &mut priced.get_mut("plan-prices").unwrap()["cells"][0];
        cell["concurrency"] = cap.clone();
        cell["service_tiers"] = fast.clone();
        validate_published(&priced, &Upstream::default()).unwrap();
        let mut refused = priced.clone();
        let cell = &mut refused.get_mut("plan-prices").unwrap()["cells"][0];
        cell["price"] = Value::Null;
        cell["refusal_reason"] = json!("Synthetic refusal");
        for field in ["service_tiers", "concurrency"] {
            let mut doc = refused["plan-prices"].clone();
            let other = if field == "concurrency" {
                "service_tiers"
            } else {
                "concurrency"
            };
            doc["cells"][0].as_object_mut().unwrap().remove(other);
            let (plans, rejects) =
                fusiform_curate::plan_prices::load_reporting_rejects(&doc.to_string());
            assert!(rejects.is_empty(), "{rejects:?}");
            let error = fusiform_curate::plan_prices::validate_entitlements(&plans).unwrap_err();
            assert!(error.contains(field), "{error}");
        }
        // A signed document in this shape stays readable, and passes the check that
        // a change to another document runs on it.
        validate_published(&refused, &Upstream::default()).unwrap();
        let received = validate_received(&refused).unwrap();
        assert_eq!(received.documents, refused);

        let dir = tempfile::tempdir().unwrap();
        for (name, docs) in [("priced.db", &priced), ("refused.db", &refused)] {
            let store = CatalogStore::open_for_store(&StorageDescriptor {
                module_id: "fusiform".into(),
                storage_namespace: "default".into(),
                isolation: Isolation::Module,
                backend: StorageBackend::Sqlite {
                    path: dir.path().join(name).to_string_lossy().into_owned(),
                },
            })
            .unwrap();
            let mut rows = ImportedTables::new();
            document_rows(&mut rows, None, docs, 3000).unwrap();
            store
                .apply_store_releases(
                    Some(&ImportedTables::new()),
                    &[ReleaseArrival {
                        published_at_ms: 3000,
                        release: StoreRelease {
                            release: 1,
                            state_hash: "a".repeat(64),
                            curation_hash: "b".repeat(64),
                            applied_at_ms: 3000,
                        },
                        rows,
                        upstream: None,
                    }],
                )
                .unwrap();
            let response =
                crate::route::serve_tool_call(&store, br#"{"name":"plan.prices","arguments":{}}"#)
                    .unwrap();
            let row = serde_json::to_value(response).unwrap()["prices"][0].clone();
            let entitled = name == "priced.db";
            assert_eq!(row.get("service_tiers"), entitled.then_some(&fast));
            assert_eq!(row.get("concurrency"), entitled.then_some(&cap));
            assert_eq!(row.get("refusal_reason").is_some(), !entitled);
        }
    }

    #[test]
    fn plan_metadata_revision_keeps_price_origin_and_real_changes_break_the_run() {
        let dir = tempfile::tempdir().unwrap();
        let make = |name: &str| StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: name.into(),
            isolation: Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: dir.path().join(name).to_string_lossy().into_owned(),
            },
        };
        let legacy = make("legacy.db");
        let plan_prices = crate::plan_prices::store_rows(crate::plan_prices::rows());
        let store = CatalogStore::open(&legacy).unwrap();
        assert!(store.append_plan_prices(&plan_prices).unwrap() > 0);
        drop(store);
        let store = CatalogStore::open(&legacy).unwrap();
        assert_eq!(store.append_plan_prices(&plan_prices).unwrap(), 0);
        assert!(store.store_documents_at(None).unwrap().is_empty());
        assert!(store.latest_store_release().unwrap().is_none());
        let db = rusqlite::Connection::open(store.path()).unwrap();
        let added: i64 = db.query_row("SELECT count(*) FROM plan_price_era WHERE quota_value_json IS NOT NULL OR service_tiers_json IS NOT NULL OR concurrency_json IS NOT NULL", [], |row| row.get(0)).unwrap();
        assert_eq!(added, 0);

        let fixture: Value =
            serde_json::from_str(include_str!("../../data/plan-prices.json")).unwrap();
        let mut raw = fixture["cells"]
            .as_array()
            .unwrap()
            .iter()
            .find(|cell| cell["quota_value"]["low"]["units"].is_u64())
            .unwrap()
            .clone();
        raw["boundary_at_ms"] = json!(1000);
        let provider = raw["provider_id"].as_str().unwrap();
        let tier = raw["tier"].as_str().unwrap();
        let low = raw["quota_value"]["low"]["units"].as_u64().unwrap();
        let original_amount = raw["price"]["minor_units"].as_i64().unwrap();
        let documents = |cell| BTreeMap::from([("plan-prices".into(), json!({"cells":[cell]}))]);
        let first = documents(raw.clone());
        let mut base_row = plan_price_claims(first.get("plan-prices"))
            .unwrap()
            .into_values()
            .flatten()
            .next()
            .unwrap()
            .1;
        base_row["id"] = json!(1);
        base_row["boundary_at_ms"] = json!(1000);
        for key in ["quota_value_json", "concurrency_json", "service_tiers_json"] {
            base_row.as_object_mut().unwrap().remove(key);
        }
        let base = ImportedTables::from([(
            "plan_price_era".into(),
            vec![base_row.as_object().unwrap().clone()],
        )]);

        let mut raised = raw.clone();
        raised["price"]["minor_units"] = json!(original_amount + 1);
        raised["boundary_at_ms"] = json!(2500);
        let raised = documents(raised);
        let mut returned = raw.clone();
        returned["boundary_at_ms"] = json!(3500);
        let returned = documents(returned);
        let mut metadata = raw.clone();
        metadata["boundary_at_ms"] = json!(3500);
        metadata["quota_value"]["low"]["units"] = json!(low + 1);
        let metadata = documents(metadata);
        let consumer = CatalogStore::open_for_store(&make("consumer.db")).unwrap();
        let prepare = |n, old, current, at| {
            let mut rows = ImportedTables::new();
            document_rows(&mut rows, old, current, at).unwrap();
            assert!(!rows.contains_key("store_document_era"));
            ReleaseArrival {
                published_at_ms: at,
                release: StoreRelease {
                    release: n,
                    state_hash: "a".repeat(64),
                    curation_hash: "b".repeat(64),
                    applied_at_ms: at,
                },
                rows,
                upstream: None,
            }
        };
        let read = |store: &CatalogStore, at: Option<i64>| {
            let mut args = json!({"provider_id":provider});
            if let Some(at) = at {
                args["at_ms"] = json!(at);
            }
            let request = json!({"name":"plan.prices","arguments":args});
            let response =
                crate::route::serve_tool_call(store, &serde_json::to_vec(&request).unwrap())
                    .unwrap();
            let value = serde_json::to_value(response).unwrap();
            value["prices"]
                .as_array()
                .unwrap()
                .iter()
                .find(|cell| cell["tier"] == tier)
                .unwrap()
                .clone()
        };
        let legacy = read(&store, None);
        let asserted = crate::plan_prices::rows()
            .iter()
            .filter(|plan| plan.provider_id == provider && plan.tier == tier)
            .map(|p| p.boundary_at_ms)
            .max()
            .unwrap();
        assert_eq!(legacy["boundary_at_ms"], asserted);

        consumer
            .apply_store_releases(Some(&base), &[prepare(1, None, &first, 2000)])
            .unwrap();
        let prior = read(&consumer, Some(1500));
        assert!(prior.get("quota_value").is_none());
        assert_eq!(prior["boundary_at_ms"], 1000);
        let current = read(&consumer, None);
        assert_eq!(current["quota_value"]["low"]["units"], low);
        assert_eq!(current["boundary_at_ms"], 1000);

        consumer
            .apply_store_releases(
                None,
                &[
                    prepare(2, Some(&first), &raised, 3000),
                    prepare(3, Some(&raised), &returned, 4000),
                    prepare(4, Some(&returned), &metadata, 5000),
                ],
            )
            .unwrap();
        let raised = read(&consumer, Some(2600));
        assert_eq!(raised["price"]["minor_units"], original_amount + 1);
        assert_eq!(raised["boundary_at_ms"], 2500);
        assert_eq!(
            read(&consumer, Some(4500))["quota_value"]["low"]["units"],
            low
        );
        let current = read(&consumer, None);
        assert_eq!(current["price"]["minor_units"], original_amount);
        assert_eq!(current["quota_value"]["low"]["units"], low + 1);
        assert_eq!(current["boundary_at_ms"], 3500);

        // The stored metadata row at 5000 carries the old price. An effective
        // price at 4500 cannot make that row distinguishable from a reprice.
        let mut delayed_price = raw.clone();
        delayed_price["boundary_at_ms"] = json!(4500);
        delayed_price["price"]["minor_units"] = json!(original_amount + 2);
        consumer
            .apply_store_releases(
                None,
                &[prepare(5, Some(&metadata), &documents(delayed_price), 5500)],
            )
            .unwrap();
        assert_eq!(
            read(&consumer, Some(4999))["price"]["minor_units"],
            original_amount + 2
        );
        assert_eq!(
            read(&consumer, Some(5000))["price"]["minor_units"],
            original_amount
        );
    }
}
