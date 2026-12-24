//! Pay per use for the API keys of every provider that sells by list price.
//!
//! The hand-kept document names only a few providers. Without an entry, a
//! reader can't count a call against a person's spending limit, so the limit
//! would never take effect for all the others. A provider that publishes a price
//! for its models charges its keys by use, unless a plan can pay for the same key.
//!
//! The rule only ever says `metered_api`. That a key is covered by a
//! subscription needs a source of its own, in the hand-kept document.

use std::collections::BTreeSet;

use fusiform_core::SourceId;
use fusiform_protocol::{ChargeAuthMethod, ChargeBasis, ChargeBasisSource, ChargeBasisWire};
use fusiform_store::{CatalogError, CatalogStore};

/// No entry starts before 2026-12-23T00:00:00Z, when the rule was introduced.
/// Earlier calls keep the answer that readers were given at the time.
const RULE_BEGINS_MS: i64 = 1_797_984_000_000;

/// The words in which models.dev defines the prices that the entries follow from.
const PRICE_FIELD_REF: &str =
    "https://github.com/anomalyco/models.dev/blob/dev/README.md#api-reference";
const PRICE_FIELD_QUOTE: &str = "Cost per million input tokens (USD)";

/// Providers where a flat plan or its allowance pays for the calls of the same
/// API key before anything else, each with the reason and the page that says so.
/// Which of the two pays for a call is not visible from here, so the basis stays
/// unknown until a person sets it.
///
/// An API that charges by use doesn't belong here if an optional plan only adds
/// credit to it: counting too much is the safe side for a spending limit.
const PLAN_KEYS: &[(&str, &str, &str)] = &[
    (
        "abacus",
        "The ChatLLM subscription comes with RouteLLM API calls and their credits",
        "https://abacus.ai/help/route-llm",
    ),
    (
        "abliteration-ai",
        "A Pro or Max plan's included usage pays before the prepaid balance",
        "https://abliteration.ai/pricing",
    ),
    (
        "ambient",
        "The key of a subscribed account draws on the plan's monthly allowance",
        "https://ambient.xyz/docs/build/x402-subscriptions",
    ),
    (
        "augure",
        "On an Ultra plan, keys draw on the plan's allowance instead of being metered",
        "https://augureai.ca/docs/api",
    ),
    (
        "boundless",
        "A plan pays for calls to open models through the person's own API key",
        "https://boundless.network/pricing",
    ),
    (
        "claudinio",
        "The API key belongs to a flat-rate subscription",
        "https://claudin.io/",
    ),
    (
        "commandcode",
        "From the GOAT plan up, the plan's allowance pays for API requests",
        "https://commandcode.ai/docs/provider",
    ),
    (
        "elevenlabs",
        "A subscription's included credits are used before the prepaid balance",
        "https://elevenlabs.io/docs/overview/administration/pay-as-you-go",
    ),
    (
        "empiriolabs",
        "A plan's weekly allowance pays before the credit balance",
        "https://docs.empiriolabs.ai/plans",
    ),
    (
        "github-copilot",
        "Every Copilot plan includes a monthly allowance of AI credits",
        "https://docs.github.com/en/copilot/concepts/billing-and-usage/individuals/billing",
    ),
    (
        "inference-coop",
        "A member's monthly allowance pays for chat and API before bought credits",
        "https://inference.coop/",
    ),
    (
        "iteracompute",
        "A Monthly Token Plan pays for API key calls until its allowance is used up",
        "https://iteracompute.com/docs.html",
    ),
    (
        "jiekou",
        "The Token Plan quota is used before the pay-as-you-go balance",
        "https://jiekou.ai/en/pricing",
    ),
    (
        "kenari",
        "A subscription covers chat calls to the models in its package",
        "https://kenari.id/docs/billing",
    ),
    (
        "melious",
        "A coding subscription pays for calls with the ordinary API key",
        "https://melious.ai/coding-subscription",
    ),
    (
        "moneo",
        "A subscription's token allowance pays before the balance",
        "https://moneo.one/price.html",
    ),
    (
        "morph",
        "The Ultra plan covers its models on the person's API keys at no charge per token",
        "https://docs.morphllm.com/ultra-plan",
    ),
    (
        "nan",
        "A membership includes inference, and its key draws on the member's pool",
        "https://nan.builders/docs/models",
    ),
    (
        "nano-gpt",
        "The subscription pays for the models that it includes, on the same API key",
        "https://docs.nano-gpt.com/api-reference/miscellaneous/billing-override",
    ),
    (
        "neuralwatt",
        "The subscription's energy allowance is always used before credits",
        "https://docs.neuralwatt.com/billing/faq",
    ),
    (
        "novita-ai",
        "The Coding Plan quota is used before the account balance",
        "https://docs.novita.ai/guides/LLM-FAQ",
    ),
    (
        "poe",
        "API calls use the points of the person's Poe subscription",
        "https://creator.poe.com/docs/external-applications/openai-compatible-api",
    ),
    (
        "refuseless",
        "A subscription's allowance can pay for a key's calls instead of its credits",
        "https://docs.refuseless.com/api/credits",
    ),
    (
        "regolo-ai",
        "A subscription includes calls to the core models",
        "https://regolo.ai/pricing/",
    ),
    (
        "standardcompute",
        "The API key spends the monthly compute budget of a plan",
        "https://standardcompute.com/pricing",
    ),
    (
        "subconscious",
        "A Team Token Plan's daily allowance pays before requests bill per token",
        "https://www.subconscious.dev/pricing",
    ),
    (
        "synthetic",
        "Calls of a subscriber count against the subscription's rate limit",
        "https://synthetic.new/pricing/models",
    ),
    (
        "tencent-token-plan",
        "The key belongs to a monthly Token Plan",
        "https://cloud.tencent.com/document/product/1823/130060",
    ),
    (
        "tencent-token-plan-intl",
        "The key belongs to a monthly Token Plan",
        "https://cloud.tencent.com/document/product/1823/130060",
    ),
    (
        "tokenharbor",
        "A Pass allowance is used automatically for the models that it covers",
        "https://tokenharbor.ai/faq",
    ),
    (
        "xpersona",
        "A monthly package's compute allowance pays for the key's requests",
        "https://www.xpersona.co/docs",
    ),
    (
        "zro",
        "A plan's monthly usage is used up before bought usage packs",
        "https://zro.moonmath.ai/docs/plans",
    ),
];

/// One entry for each time in which a provider sold by list price, unless the
/// hand-kept document has an entry for its API key, the provider has a plan
/// price, or it is one of [`PLAN_KEYS`].
pub(super) fn entries(
    store: &CatalogStore,
    hand_kept: &[ChargeBasisWire],
) -> Result<Vec<ChargeBasisWire>, CatalogError> {
    let priced = store.priced_providers(SourceId::ModelsDev, RULE_BEGINS_MS)?;
    let plans = store.plan_providers()?;
    let decided: BTreeSet<&str> = hand_kept
        .iter()
        .filter(|row| row.auth_method.0 == ChargeAuthMethod::APIKEY)
        .map(|row| row.provider_id.as_str())
        .chain(plans.iter().map(String::as_str))
        .chain(PLAN_KEYS.iter().map(|(provider_id, _, _)| *provider_id))
        .collect();
    Ok(priced
        .iter()
        .filter(|(provider_id, _)| !decided.contains(provider_id.as_str()))
        .flat_map(|(provider_id, spans)| {
            spans.iter().map(move |span| ChargeBasisWire {
                provider_id: provider_id.clone(),
                auth_method: ChargeAuthMethod(ChargeAuthMethod::APIKEY.into()),
                basis: ChargeBasis(ChargeBasis::METERED_API.into()),
                established_at_ms: span.from_ms,
                until_ms: span.until_ms,
                // Nobody has to read a page again: the entry ends with the prices.
                review_by_ms: None,
                source: ChargeBasisSource {
                    source_ref: PRICE_FIELD_REF.into(),
                    quote: PRICE_FIELD_QUOTE.into(),
                    note: Some(format!(
                        "Follows from the list prices at https://models.dev/providers/{provider_id}/; \
                         a person can set another basis for their key."
                    )),
                },
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
    use fusiform_core::{BoundaryKind, Timestamp};
    use fusiform_store::{FactKey, NewEra, NewPlanPrice};
    use serde_json::{json, Value};

    const PRICED: &str = r#"{"state":"priced","units":5,"exponent":9,"currency":"USD"}"#;
    const ZERO: &str = r#"{"state":"stated_zero"}"#;
    const HOUR: i64 = 3_600_000;

    fn descriptor(dir: &tempfile::TempDir) -> StorageDescriptor {
        StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: "default".into(),
            isolation: Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: dir.path().join("store.db").to_str().unwrap().into(),
            },
        }
    }

    fn write(store: &CatalogStore, provider: &str, fact: &str, value: &str, at: i64) {
        store
            .append_eras(&[NewEra {
                source: SourceId::ModelsDev,
                provider_id: provider.into(),
                model_id: "model".into(),
                fact_key: FactKey::from_stored(fact.into()),
                value_json: value.into(),
                boundary_at: Timestamp(at),
                boundary_kind: BoundaryKind::Seed,
                observation_id: None,
            }])
            .unwrap();
    }

    fn sell(store: &CatalogStore, provider: &str, rate: &str, at: i64) {
        write(store, provider, "existence", r#""present""#, at);
        write(store, provider, "rate.input", rate, at);
    }

    fn keep_by_hand(store: &CatalogStore, entries: Value) {
        crate::curation::append_snapshot_documents(
            store,
            &std::collections::BTreeMap::from([(
                "charge-basis".into(),
                json!({"schema":"charge-basis/v1", "entries":entries}),
            )]),
            1,
        )
        .unwrap();
    }

    fn served(store: &CatalogStore, arguments: Value) -> Value {
        let call = json!({"name":"plan.prices", "arguments":arguments});
        let reply = crate::route::serve_tool_call(store, call.to_string().as_bytes()).unwrap();
        serde_json::to_value(reply).unwrap()["charge_basis"].take()
    }

    fn entry(provider: &str, from: i64) -> Value {
        json!({
            "provider_id": provider, "auth_method":"apikey", "basis":"metered_api",
            "established_at_ms": from,
            "source": {
                "ref": "https://github.com/anomalyco/models.dev/blob/dev/README.md#api-reference",
                "quote": "Cost per million input tokens (USD)",
                "note": format!("Follows from the list prices at https://models.dev/providers/{provider}/; \
                    a person can set another basis for their key."),
            },
        })
    }

    #[test]
    fn a_provider_with_a_list_price_is_pay_per_use_unless_something_else_decides() {
        let dir = tempfile::tempdir().unwrap();
        let store = CatalogStore::open(&descriptor(&dir)).unwrap();
        let hand_kept = |provider: &str, method: &str, basis: &str| {
            json!({"provider_id":provider, "auth_method":method, "basis":basis,
                "established_at_ms":RULE_BEGINS_MS + HOUR,
                "source":{"ref":"https://example.test/billing", "quote":"Synthetic billing."}})
        };
        let by_plan = hand_kept("kept", "apikey", "subscription_included");
        let sign_in = hand_kept("seller", "oauth", "subscription_included");
        keep_by_hand(&store, json!([by_plan, sign_in]));
        let refused_plan = NewPlanPrice {
            provider_id: "planned".into(),
            tier: "team".into(),
            name: None,
            minor_units: None,
            exponent: None,
            currency: None,
            period: None,
            boundary_at_ms: 1,
            established_by: "reader".into(),
            established_at_ms: 1,
            review_by_ms: 2,
            source_ref: "https://example.test/plans".into(),
            refusal_reason: Some("no published price".into()),
        };
        store.append_plan_prices(&[refused_plan]).unwrap();
        let (plan_key, _, _) = PLAN_KEYS[0];
        for provider in ["seller", "kept", "planned", plan_key] {
            sell(&store, provider, PRICED, 1000);
        }
        sell(&store, "free", ZERO, 1000);
        sell(&store, "withdrawn", PRICED, 1000);
        write(&store, "withdrawn", "existence", r#""absent""#, 2000);

        let now = RULE_BEGINS_MS + 2 * HOUR;
        assert_eq!(
            served(&store, json!({"at_ms": now})),
            json!([by_plan, entry("seller", RULE_BEGINS_MS), sign_in])
        );
        // A hand-kept entry decides for all dates, not only from its own start.
        assert_eq!(
            served(&store, json!({"at_ms": RULE_BEGINS_MS})),
            json!([entry("seller", RULE_BEGINS_MS)])
        );
        assert_eq!(
            served(&store, json!({"at_ms": RULE_BEGINS_MS - 1})),
            json!([])
        );
    }

    #[test]
    fn a_borrowed_price_is_not_the_providers_own() {
        let dir = tempfile::tempdir().unwrap();
        let store = CatalogStore::open(&descriptor(&dir)).unwrap();
        crate::curation::load_snapshot_curation(&store, i64::MAX).unwrap();
        let creator = "zai";
        for provider in [creator, "reseller"] {
            write(&store, provider, "existence", r#""present""#, 1000);
            write(&store, provider, "model.family", r#""glm""#, 1000);
            write(&store, provider, "model.open_weights", "true", 1000);
        }
        write(&store, creator, "rate.input", PRICED, 1000);
        let request = br#"{"provider_id":"reseller","model_id":"model"}"#;
        let reply = crate::route::serve_catalog_get(&store, request).unwrap();
        assert_eq!(
            reply.models["reseller/model"]["rate.input"]["inherited_from"]["provider_id"], creator,
            "control: the reply borrows the price"
        );
        let basis = served(&store, json!({"at_ms": RULE_BEGINS_MS}));
        let providers: Vec<_> = basis
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row.get("review_by_ms").is_none())
            .map(|row| row["provider_id"].as_str().unwrap())
            .collect();
        assert_eq!(providers, [creator]);
    }

    #[test]
    fn an_entry_begins_and_ends_with_the_prices() {
        let dir = tempfile::tempdir().unwrap();
        let store = CatalogStore::open(&descriptor(&dir)).unwrap();
        let [first, lost, again] = [1, 5, 9].map(|hours| RULE_BEGINS_MS + hours * HOUR);
        sell(&store, "seller", PRICED, first);
        write(&store, "seller", "rate.input", ZERO, lost);
        write(&store, "seller", "rate.input", PRICED, again);

        let at = |store: &CatalogStore, at: i64| served(store, json!({"at_ms": at}));
        let mut ended = entry("seller", first);
        ended["until_ms"] = json!(lost);
        let timeline = json!([ended, entry("seller", again)]);
        let expected = [
            (first - 1, json!([])),
            (first, json!([entry("seller", first)])),
            (lost - 1, json!([entry("seller", first)])),
            (lost, json!([ended])),
            (again - 1, json!([ended])),
            (again, timeline.clone()),
        ];
        for (instant, answer) in &expected {
            assert_eq!(at(&store, *instant), *answer, "at {instant}");
        }
        assert_eq!(at(&store, again), timeline, "the same from read to read");

        drop(store);
        let store = CatalogStore::open(&descriptor(&dir)).unwrap();
        for (instant, answer) in &expected {
            assert_eq!(
                at(&store, *instant),
                *answer,
                "at {instant} after a restart"
            );
        }
    }

    #[test]
    fn a_self_hosted_free_search_provider_gets_no_charge_basis_entry() {
        let dir = tempfile::tempdir().unwrap();
        let store = CatalogStore::open(&descriptor(&dir)).unwrap();
        crate::curation::load_snapshot_curation(&store, i64::MAX).unwrap();
        let at = RULE_BEGINS_MS + 2 * HOUR;
        let request = br#"{"provider_id":"searxng","model_id":"search"}"#;
        let reply = crate::route::serve_catalog_get(&store, request).unwrap();
        assert_eq!(
            reply.models["searxng/search"]["rate.request.per_request"],
            json!({"state":"stated_zero", "per":1}),
            "control: the provider has a price, and it is zero"
        );
        // The rule reads models.dev's prices, so state the same zero there too.
        let zero = r#"{"state":"stated_zero","per":1}"#;
        sell(&store, "searxng", ZERO, RULE_BEGINS_MS);
        write(
            &store,
            "searxng",
            "rate.request.per_request",
            zero,
            RULE_BEGINS_MS,
        );

        let basis = served(&store, json!({"at_ms": at}));
        let rows = basis.as_array().unwrap();
        assert!(
            rows.iter()
                .any(|row| row["provider_id"] == "kagi" && row["basis"] == "metered_api"),
            "hand-kept paid search basis must be served: {basis}"
        );
        assert!(
            !rows.iter().any(|row| row["provider_id"] == "searxng"),
            "self-hosted SearXNG must not be reported as pay per use: {basis}"
        );

        // Non-vacuity: a positive list price for `searxng` does derive
        // `metered_api` on the same read, so the absence above comes from
        // having no price above zero rather than from a special exclusion.
        sell(&store, "searxng", PRICED, RULE_BEGINS_MS + HOUR);
        let priced_basis = served(&store, json!({"at_ms": at}));
        assert!(
            priced_basis
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["provider_id"] == "searxng" && row["basis"] == "metered_api"),
            "a positive list price must derive metered_api: {priced_basis}"
        );
    }

    #[test]
    fn the_current_list_is_enough_before_the_history_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let store = CatalogStore::open_for_store(&descriptor(&dir)).unwrap();
        // Now is always later than this snapshot.
        let snapshot = RULE_BEGINS_MS + 1;
        let era = |fact: &str, value: &str| {
            json!({"source":"models.dev", "provider_id":"seller", "model_id":"model",
                "fact_key":fact, "value_json":value, "boundary_kind":"seed",
                "boundary_at_ms":snapshot})
            .as_object()
            .unwrap()
            .clone()
        };
        let arrival = fusiform_store::ReleaseArrival {
            published_at_ms: snapshot,
            release: fusiform_store::StoreRelease {
                release: 7,
                state_hash: "a".repeat(64),
                curation_hash: "b".repeat(64),
                applied_at_ms: snapshot,
            },
            rows: fusiform_store::ImportedTables::from([(
                "era".into(),
                vec![era("existence", r#""present""#), era("rate.input", PRICED)],
            )]),
            upstream: None,
        };
        let mut spool = Vec::new();
        arrival.spool(&mut spool, None).unwrap();
        store.apply_current_catalog(spool.as_slice(), 7, 7).unwrap();
        assert!(!store.has_complete_history().unwrap(), "control");
        assert_eq!(
            served(&store, json!({})),
            json!([entry("seller", snapshot)])
        );
    }

    #[test]
    fn every_exception_gives_one_reason_and_its_page() {
        let ids: Vec<_> = PLAN_KEYS.iter().map(|(provider, _, _)| provider).collect();
        assert!(ids.is_sorted_by(|a, b| a < b), "sorted, each once: {ids:?}");
        for (provider, reason, link) in PLAN_KEYS {
            assert!(!reason.is_empty(), "{provider}");
            assert!(link.starts_with("https://"), "{provider}");
        }
    }
}
